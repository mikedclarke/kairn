//! Note edits lock across reading and atomic replacement. Line edits verify
//! or relocate their expected text; buffer saves reconcile their baseline.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{Local, NaiveDate};

use crate::blocks::section_end_line as section_end_insert_idx;
use crate::file_lock::NoteLock;
use crate::tasks::toggle_task_line;
use crate::vault::{daily_file, daily_path};

/// Append a captured line to a day's note as an open task, creating the file
/// if the day has none yet. A day from today onward that is created here
/// starts from the daily template when `template_rule` (the configured
/// daily-template rule) applies to that day, matching what the app shows
/// for an empty day, so a capture never flattens the template layout the
/// user was looking at. Returns the file written.
pub fn append_to_day(
    root: &Path,
    date: NaiveDate,
    text: &str,
    template_rule: &str,
) -> io::Result<PathBuf> {
    let path = ensure_day_note(root, date, template_rule)?;
    append_line(&path, &format!("* {}", text.trim()))?;
    Ok(path)
}

/// The day's note file, seeded from the daily template first when the day
/// has no note yet (today onward, when `template_rule` applies), so a write
/// that follows lands in the same layout the app would show for that day.
/// The file itself may still not exist afterwards (a past day, or no
/// template): appends create it bare.
pub fn ensure_day_note(
    root: &Path,
    date: NaiveDate,
    template_rule: &str,
) -> io::Result<PathBuf> {
    let path = daily_file(root, date).unwrap_or_else(|| daily_path(root, date));
    if !path.exists()
        && date >= Local::now().date_naive()
        && crate::template::template_applies(template_rule, date)
        && let Some(seed) = crate::template::daily_template(root)
    {
        // The day's masthead titles it, so drop a redundant leading `# title`.
        create_note_if_absent(&path, crate::template::strip_daily_title(&seed))?;
    }
    Ok(path)
}

/// Capture a line of input into a day's note: the quick-capture flow the app
/// and the CLI share. Blank input is a no-op; anything else lands as an open
/// task. Returns the file written, `None` when there was nothing to write.
pub fn capture(
    root: &Path,
    date: NaiveDate,
    text: &str,
    template_rule: &str,
) -> io::Result<Option<PathBuf>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    append_to_day(root, date, text, template_rule).map(Some)
}

/// Append `line` (which may contain newlines) to a note, re-reading the file
/// first so a buffer that went stale since render can never clobber content
/// written meanwhile. A missing file is created. The file's own trailing
/// newline and line-ending conventions are preserved. Returns the index the
/// appended text starts at.
pub fn append_line(path: &Path, line: &str) -> io::Result<usize> {
    let _lock = lock_for_create(path)?;
    append_line_locked(path, line)
}

fn append_line_locked(path: &Path, line: &str) -> io::Result<usize> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let (text, idx) = append_line_in_text(&text, line);
    atomic_write(path, &text)?;
    Ok(idx)
}

pub fn append_line_in_text(existing: &str, line: &str) -> (String, usize) {
    let mut text = existing.to_owned();
    let idx = text.lines().count();
    let crlf = text.contains("\r\n");
    let ending = if crlf { "\r\n" } else { "\n" };
    let line = if crlf {
        line.replace('\n', "\r\n")
    } else {
        line.to_string()
    };
    let trailing_newline = text.is_empty() || text.ends_with('\n');
    if !trailing_newline {
        text.push_str(ending);
    }
    text.push_str(&line);
    if trailing_newline {
        text.push_str(ending);
    }
    (text, idx)
}

/// Create a note only if nothing exists at `path`; an existing file is left
/// untouched (a wiki link in a synced note must never overwrite a real
/// note). Returns whether the file was created.
pub fn create_note_if_absent(path: &Path, content: &str) -> io::Result<bool> {
    let _lock = lock_for_create(path)?;
    match fs::symlink_metadata(path) {
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    crate::atomic_file::publish(path, false, |file| {
        use std::io::Write;
        file.write_all(content.as_bytes())
    })
}

/// Replace a note under the shared lock. For snapshot-based edits, use
/// [`save_text`] or hold a [`NoteLock`] across reconciliation and replacement.
pub fn write_note(path: &Path, content: &str) -> io::Result<()> {
    NoteLock::acquire(path)?.write_text(content)
}

pub struct TextSave {
    pub text: String,
    pub conflict_copy: Option<PathBuf>,
}

pub fn save_text(path: &Path, baseline: &str, local: &str) -> io::Result<TextSave> {
    save_text_impl(path, baseline, local, false, crate::merge3)
}

/// Save a local-first note, allowing an explicitly edited missing note to be created.
/// Lines both sides inserted at one point are both kept ([`crate::merge3_keep_both`]):
/// this is the phone's save path, where another device appending to the same
/// note while it is open is the everyday case rather than a conflict.
pub fn save_note_text(path: &Path, baseline: &str, local: &str) -> io::Result<TextSave> {
    save_text_impl(path, baseline, local, true, crate::merge3_keep_both)
}

fn save_text_impl(
    path: &Path,
    baseline: &str,
    local: &str,
    create: bool,
    merge: fn(&str, &str, &str) -> crate::Merged,
) -> io::Result<TextSave> {
    if create && let Some(parent) = path.parent() { fs::create_dir_all(parent)?; }
    let _lock = NoteLock::acquire(path)?;
    let disk = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if create && e.kind() == io::ErrorKind::NotFound => baseline.to_owned(),
        Err(e) => return Err(e),
    };
    let merged = merge(
        &baseline.replace("\r\n", "\n"),
        &disk.replace("\r\n", "\n"),
        &local.replace("\r\n", "\n"),
    );
    let conflict_copy = if merged.conflicts.is_empty() {
        None
    } else {
        Some(crate::write_conflict_copy(path, local)?)
    };
    let text = if disk.contains("\r\n") {
        merged.text.replace('\n', "\r\n")
    } else {
        merged.text
    };
    if text != disk || (create && !path.exists()) {
        atomic_write(path, &text)?;
    }
    Ok(TextSave { text, conflict_copy })
}

/// Resolve a sync conflict by adopting the conflict copy: the current note
/// moves to the vault trash (the losing version stays recoverable from
/// `Notes/@Trash/`) and the copy is renamed into its place. A note that
/// vanished, leaving only the copy, is simply recreated by the rename.
pub fn adopt_conflict_copy(root: &Path, note: &Path, copy: &Path) -> io::Result<()> {
    let _note_lock = NoteLock::acquire(note)?;
    let _copy_lock = NoteLock::acquire(copy)?;
    if note.exists() {
        trash_note_locked(root, note)?;
    }
    fs::rename(copy, note)
}

/// A file stem the user typed for a new or renamed note, checked before it
/// touches the filesystem: non-empty, no path separators, and not dot- or
/// `@`-prefixed (hidden files and NotePlan's special folders).
fn checked_stem(stem: &str) -> io::Result<&str> {
    let stem = stem.trim();
    let bad = stem.is_empty()
        || stem.contains(['/', '\\'])
        || stem.starts_with('.')
        || stem.starts_with('@');
    if bad {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "note names can't be empty or start with '.' or '@', and can't contain '/'",
        ));
    }
    Ok(stem)
}

/// Move a note into the vault's trash folder (`Notes/@Trash/`), NotePlan's
/// soft-delete convention; nothing here ever hard-deletes. A name collision
/// in the trash gets a numbered suffix. Returns where the note ended up.
pub fn trash_note(root: &Path, path: &Path) -> io::Result<PathBuf> {
    let _lock = NoteLock::acquire(path)?;
    trash_note_locked(root, path)
}

fn trash_note_locked(root: &Path, path: &Path) -> io::Result<PathBuf> {
    let trash = root.join("Notes").join("@Trash");
    if path.starts_with(&trash) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "note is already in the trash",
        ));
    }
    fs::create_dir_all(&trash)?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let stem = path.file_stem().unwrap_or(name).to_string_lossy().into_owned();
    let ext = path.extension().map(|e| e.to_string_lossy().into_owned());
    let mut dest = trash.join(name);
    let mut n = 2;
    let mut dest_lock = NoteLock::acquire(&dest)?;
    while dest.exists() {
        let candidate = match &ext {
            Some(ext) => format!("{stem} {n}.{ext}"),
            None => format!("{stem} {n}"),
        };
        dest = trash.join(candidate);
        dest_lock = NoteLock::acquire(&dest)?;
        n += 1;
    }
    fs::rename(path, &dest)?;
    drop(dest_lock);
    Ok(dest)
}

/// Rename a note in place: same folder, extension preserved. Never
/// overwrites — a stem that already names a sibling file is an error.
/// Returns the new path.
pub fn rename_note(path: &Path, new_stem: &str) -> io::Result<PathBuf> {
    let new_stem = checked_stem(new_stem)?;
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("md");
    let dest = path.with_file_name(format!("{new_stem}.{ext}"));
    if dest == path {
        return Ok(dest);
    }
    let _source_lock = NoteLock::acquire(path)?;
    let _dest_lock = NoteLock::acquire(&dest)?;
    if dest.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("a note named \"{new_stem}\" already exists here"),
        ));
    }
    fs::rename(path, &dest)?;
    Ok(dest)
}

/// Move a note or notes-folder into `dest_dir`, keeping its name (the
/// Notes tree's drag-to-a-folder). A note keeps its filename, so its title
/// and every wiki link to it stay valid. Refuses to move a folder into
/// itself or a descendant, refuses to overwrite an existing name, and
/// treats a move into the item's own folder as a no-op. Returns the new
/// path.
pub fn move_note(path: &Path, dest_dir: &Path) -> io::Result<PathBuf> {
    let Some(file_name) = path.file_name() else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "nothing to move"));
    };
    let dest = dest_dir.join(file_name);
    if dest == path {
        return Ok(dest);
    }
    if path.is_dir() && dest_dir.starts_with(path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "can't move a folder into itself",
        ));
    }
    let _source_lock = NoteLock::acquire(path)?;
    let _dest_lock = NoteLock::acquire(&dest)?;
    if dest.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("\"{}\" already exists here", file_name.to_string_lossy()),
        ));
    }
    fs::rename(path, &dest)?;
    Ok(dest)
}

pub fn rename_path(path: &Path, dest: &Path) -> io::Result<()> {
    if path == dest {
        return Ok(());
    }
    let _source_lock = NoteLock::acquire(path)?;
    let _dest_lock = NoteLock::acquire(dest)?;
    if dest.exists() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "destination already exists"));
    }
    fs::rename(path, dest)
}

/// Create a note named by the user inside `dir`, seeded with a title
/// heading. An existing note of that name is left untouched and returned
/// as-is (same posture as wiki-link creation). Returns the note's path.
pub fn new_note_in(dir: &Path, name: &str) -> io::Result<PathBuf> {
    let name = checked_stem(name)?;
    let path = dir.join(format!("{name}.md"));
    create_note_if_absent(&path, &format!("# {name}\n"))?;
    Ok(path)
}

/// Create a subfolder of `dir` named by the user. Never overwrites: an
/// existing file or folder of that name is an error. Returns the new path.
pub fn create_folder_in(dir: &Path, name: &str) -> io::Result<PathBuf> {
    let name = checked_stem(name)?;
    let path = dir.join(name);
    if path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("\"{name}\" already exists here"),
        ));
    }
    fs::create_dir(&path)?;
    Ok(path)
}

/// Create a fresh, untitled note in `dir`, seeded with an empty `# ` heading
/// so the caret can land after it and the user just types the title — which
/// then renames the file (see [`note_title_stem`]), NotePlan-style. Picks the
/// first free "Untitled" name. Returns the note's path.
pub fn new_untitled_note_in(dir: &Path) -> io::Result<PathBuf> {
    let mut path = dir.join("Untitled.md");
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("Untitled {n}.md"));
        n += 1;
    }
    create_note_if_absent(&path, "# \n")?;
    Ok(path)
}

/// Whether `stem` is a name [`new_untitled_note_in`] hands out ("Untitled",
/// "Untitled 2", ...). Title-driven renaming applies only to these: a note
/// that already carries a real name must never be moved on disk just because
/// its first heading was edited (wiki links to it would silently dangle).
pub fn is_untitled_stem(stem: &str) -> bool {
    match stem.strip_prefix("Untitled") {
        Some("") => true,
        Some(rest) => rest
            .strip_prefix(' ')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

/// The filename stem a note's title implies: the text of its first heading
/// (the `# Title` line new notes are seeded with), sanitised into something
/// safe to name a file. `None` when the first non-empty line isn't a heading,
/// or nothing usable is left after cleaning — the caller then leaves the name
/// alone. This is how a regular note's file follows its title.
pub fn note_title_stem(text: &str) -> Option<String> {
    let line = text.lines().find(|l| !l.trim().is_empty())?;
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|b| *b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &trimmed[hashes..];
    // ATX headings need whitespace after the hashes; "#project" is a tag-like
    // first line, not a title.
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    sanitize_title_stem(rest.trim())
}

/// Turn heading text into a safe file stem: path separators and colons become
/// dashes, and the leading/trailing characters that would make a bad or hidden
/// filename are trimmed. `None` when nothing usable is left.
fn sanitize_title_stem(title: &str) -> Option<String> {
    let cleaned: String = title
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | ':') { '-' } else { c })
        .collect();
    let cleaned = cleaned
        .trim()
        .trim_start_matches(['.', '@'])
        .trim_end_matches('.')
        .trim();
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

fn lock_for_create(path: &Path) -> io::Result<NoteLock> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    NoteLock::acquire(path)
}

pub(crate) fn atomic_write(path: &Path, content: &str) -> io::Result<()> {
    crate::atomic_file::publish(path, true, |file| {
        use std::io::Write;
        file.write_all(content.as_bytes())
    }).map(|_| ())
}

/// Rewrite one line of a note's full text. `expected` is the line as it read
/// when rendered: if the text has changed underneath us and the line has
/// moved, it is found again by content, but only when the match is
/// unambiguous. Duplicate matches (blank lines above all) mean the right
/// line cannot be known, so nothing is edited and the caller reloads rather
/// than guessing. `edit` maps the current line to its replacement (which may
/// span multiple lines); line endings are preserved. Returns the new text
/// and the index the edit actually landed on, so a caller tracking the line
/// can stay honest after relocation.
fn edit_line_in_text(
    text: &str,
    line_idx: usize,
    expected: &str,
    edit: impl FnOnce(&str) -> Option<String>,
) -> Option<(String, usize)> {
    fn content(seg: &str) -> &str {
        let s = seg.strip_suffix('\n').unwrap_or(seg);
        s.strip_suffix('\r').unwrap_or(s)
    }
    let segs: Vec<&str> = text.split_inclusive('\n').collect();
    let idx = if segs.get(line_idx).is_some_and(|s| content(s) == expected) {
        line_idx
    } else {
        let mut matches = segs
            .iter()
            .enumerate()
            .filter(|(_, s)| content(s) == expected)
            .map(|(i, _)| i);
        let only = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        only
    };
    let line = content(segs[idx]);
    let ending = &segs[idx][line.len()..];
    let new_line = edit(line)?;
    // A replacement that splits the line must split with the file's own
    // ending; injecting a bare LF into a CRLF file leaves mixed endings.
    let new_line = if text.contains("\r\n") {
        new_line.replace('\n', "\r\n")
    } else {
        new_line
    };
    let mut out = String::with_capacity(text.len() + 32);
    for (i, seg) in segs.iter().enumerate() {
        if i == idx {
            out.push_str(&new_line);
            out.push_str(ending);
        } else {
            out.push_str(seg);
        }
    }
    Some((out, idx))
}

/// Toggle the task at `line_idx` between open and done. See
/// [`edit_line_in_text`] for the relocation contract.
pub fn toggle_task_in_text(text: &str, line_idx: usize, expected: &str) -> Option<String> {
    edit_line_in_text(text, line_idx, expected, toggle_task_line)
        .map(|(new_text, _)| new_text)
}

/// Replace the line at `line_idx` with `new_line` (which may contain
/// newlines, splitting the line). Relocates by content like toggling; `None`
/// when the line is gone or ambiguous. Writes atomically. Returns the index
/// the replacement landed on, `None` when nothing was written.
pub fn replace_line_on_disk(
    path: &Path,
    line_idx: usize,
    expected: &str,
    new_line: &str,
) -> io::Result<Option<usize>> {
    let _lock = NoteLock::acquire(path)?;
    let text = fs::read_to_string(path)?;
    let Some((new_text, idx)) =
        edit_line_in_text(&text, line_idx, expected, |_| Some(new_line.to_string()))
    else {
        return Ok(None);
    };
    atomic_write(path, &new_text)?;
    Ok(Some(idx))
}

/// Remove the line at `line_idx` from `text` entirely, taking its line
/// ending with it. The line is verified (or found again, requiring a unique
/// content match) like [`edit_line_in_text`]; `None` when it is gone or
/// ambiguous. Returns the new text and the index the line was removed from.
fn remove_line_in_text(
    text: &str,
    line_idx: usize,
    expected: &str,
) -> Option<(String, usize)> {
    fn content(seg: &str) -> &str {
        let s = seg.strip_suffix('\n').unwrap_or(seg);
        s.strip_suffix('\r').unwrap_or(s)
    }
    let segs: Vec<&str> = text.split_inclusive('\n').collect();
    let idx = if segs.get(line_idx).is_some_and(|s| content(s) == expected) {
        line_idx
    } else {
        let mut matches = segs
            .iter()
            .enumerate()
            .filter(|(_, s)| content(s) == expected)
            .map(|(i, _)| i);
        let only = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        only
    };
    let mut out = String::with_capacity(text.len());
    for (i, seg) in segs.iter().enumerate() {
        if i != idx {
            out.push_str(seg);
        }
    }
    // Removing the last line of a file without a trailing newline leaves the
    // new last line's ending dangling; drop it so the file's no-trailing-
    // newline convention survives.
    if !text.ends_with('\n') && idx == segs.len() - 1 {
        while out.ends_with('\n') || out.ends_with('\r') {
            out.pop();
        }
    }
    Some((out, idx))
}

/// Remove one line of a note on disk. Same relocation and staleness contract
/// as [`replace_line_on_disk`]; atomic write. Returns the index the line was
/// removed from, `None` when the line is gone or ambiguous and nothing was
/// written.
pub fn remove_line_on_disk(
    path: &Path,
    line_idx: usize,
    expected: &str,
) -> io::Result<Option<usize>> {
    let _lock = NoteLock::acquire(path)?;
    let text = fs::read_to_string(path)?;
    let Some((new_text, idx)) = remove_line_in_text(&text, line_idx, expected) else {
        return Ok(None);
    };
    atomic_write(path, &new_text)?;
    Ok(Some(idx))
}

/// Insert `block` (which may span lines) so it starts at line `line_idx`,
/// clamped to the end of the file. The undo half of a cross-note move:
/// puts a block back where it was taken from. A missing file is created.
/// Line-ending and trailing-newline conventions are preserved. Returns the
/// line index the block landed at.
pub fn insert_block_at_line(path: &Path, line_idx: usize, block: &str) -> io::Result<usize> {
    let _lock = lock_for_create(path)?;
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let (out, idx) = insert_block_in_text(&text, line_idx, block);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    atomic_write(path, &out)?;
    Ok(idx)
}

/// The text half of [`insert_block_at_line`].
fn insert_block_in_text(text: &str, line_idx: usize, block: &str) -> (String, usize) {
    let lines: Vec<&str> = text.lines().collect();
    let idx = line_idx.min(lines.len());
    let crlf = text.contains("\r\n");
    let ending = if crlf { "\r\n" } else { "\n" };
    let block = if crlf { block.replace('\n', "\r\n") } else { block.to_string() };
    let mut out = String::with_capacity(text.len() + block.len() + 2);
    for (i, line) in lines.iter().enumerate() {
        if i == idx {
            out.push_str(&block);
            out.push_str(ending);
        }
        out.push_str(line);
        out.push_str(ending);
    }
    if idx == lines.len() {
        out.push_str(&block);
        out.push_str(ending);
    }
    if !text.ends_with('\n') && !text.is_empty() {
        while out.ends_with('\n') || out.ends_with('\r') {
            out.pop();
        }
    }
    (out, idx)
}

/// Remove `block`'s lines from the note: the contiguous run of lines
/// exactly equal to the block's lines, required to be unique in the file so
/// a stale caller can't take out the wrong copy. The undo half of a
/// cross-note move (removing what the move inserted). Returns the line
/// index the block was removed from; `Ok(None)` when the block is gone or
/// ambiguous and nothing was written.
pub fn remove_block_lines(path: &Path, block: &str) -> io::Result<Option<usize>> {
    let _lock = NoteLock::acquire(path)?;
    let text = fs::read_to_string(path)?;
    let Some((out, idx)) = remove_block_in_text(&text, block) else {
        return Ok(None);
    };
    atomic_write(path, &out)?;
    Ok(Some(idx))
}

/// The text half of [`remove_block_lines`].
fn remove_block_in_text(text: &str, block: &str) -> Option<(String, usize)> {
    let lines: Vec<&str> = text.lines().collect();
    let block_lines: Vec<&str> = block.lines().collect();
    if block_lines.is_empty() {
        return None;
    }
    let mut starts = lines.windows(block_lines.len()).enumerate()
        .filter_map(|(i, window)| (window == block_lines).then_some(i));
    let idx = starts.next()?;
    if starts.next().is_some() {
        return None;
    }
    let crlf = text.contains("\r\n");
    let ending = if crlf { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(text.len());
    for (i, line) in lines.iter().enumerate() {
        if (idx..idx + block_lines.len()).contains(&i) {
            continue;
        }
        out.push_str(line);
        out.push_str(ending);
    }
    if !text.ends_with('\n') && !text.is_empty() {
        while out.ends_with('\n') || out.ends_with('\r') {
            out.pop();
        }
    }
    Some((out, idx))
}

/// Move `block` from the note `from` to line `line_idx` of the note `to`
/// (clamped to its end; created when missing): undoing or redoing a move
/// between notes. Returns the line the block left and the line it landed on;
/// `Ok(None)`, with both notes as they were, when `from` does not hold the
/// block exactly once.
///
/// Both notes stay locked throughout, and the block goes in before it comes
/// out: stopped half way, it is in both notes, never in neither.
pub fn move_block_between_notes(
    from: &Path,
    to: &Path,
    line_idx: usize,
    block: &str,
) -> io::Result<Option<(usize, usize)>> {
    move_block_with_hook(from, to, line_idx, block, |_| Ok(()))
}

/// [`move_block_between_notes`], calling `after_write` after each of its two
/// writes; an error from it stops the move there.
fn move_block_with_hook(
    from: &Path,
    to: &Path,
    line_idx: usize,
    block: &str,
    mut after_write: impl FnMut(usize) -> io::Result<()>,
) -> io::Result<Option<(usize, usize)>> {
    fn read_optional(lock: &NoteLock) -> io::Result<Option<String>> {
        match lock.read_text() {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    let source = match NoteLock::acquire(from) {
        Ok(lock) => lock,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let without_block = || -> io::Result<Option<(String, usize)>> {
        Ok(read_optional(&source)?.and_then(|text| remove_block_in_text(&text, block)))
    };
    if without_block()?.is_none() {
        return Ok(None);
    }
    let target = lock_for_create(to)?;
    let before = read_optional(&target)?;
    let (with_block, landed) =
        insert_block_in_text(before.as_deref().unwrap_or(""), line_idx, block);
    target.write_text(&with_block)?;
    after_write(0)?;

    // Read again: a writer that ignores the lock can have changed the source
    // since the check.
    let removed = without_block().and_then(|rest| match rest {
        Some((text, left)) => source.write_text(&text).map(|()| Some(left)),
        None => Ok(None),
    });
    if let Ok(Some(left)) = removed {
        after_write(1)?;
        return Ok(Some((left, landed)));
    }
    let taken_back = match &before {
        Some(text) => target.write_text(text),
        None => fs::remove_file(to),
    };
    if let Err(e) = taken_back {
        return Err(io::Error::new(
            e.kind(),
            format!("the moved text is now in both {} and {}: {e}", from.display(), to.display()),
        ));
    }
    removed.map(|_| None)
}

/// A heading reduced to what identifies its section: hashes, NotePlan `==`
/// highlight markers, surrounding whitespace, and case all ignored, so
/// `### ==Todays Tasks==` matches a request for `todays tasks`.
fn section_key(heading: &str) -> String {
    let s = heading.trim().trim_start_matches('#').trim();
    let s = s
        .strip_prefix("==")
        .and_then(|s| s.strip_suffix("=="))
        .map(str::trim)
        .unwrap_or(s);
    s.to_lowercase()
}

/// Where `addition` should land to sit at the end of `section`: after the
/// section's last content line, before any trailing blank lines or `---`
/// rules (those belong to the boundary, not the content). The section is the
/// first heading whose text matches `section` (see [`section_key`]) and runs
/// to the next heading of the same or higher level. `None` when no heading
/// matches.
fn section_insert_idx(lines: &[&str], section: &str) -> Option<usize> {
    let key = section_key(section);
    if key.is_empty() {
        return None;
    }
    let level_of = |line: &str| match crate::parse::parse_line(line) {
        crate::parse::Line::Heading { level, .. } => Some(level),
        _ => None,
    };
    let (start, level) = lines
        .iter()
        .enumerate()
        .find_map(|(i, l)| level_of(l).filter(|_| section_key(l) == key).map(|lv| (i, lv)))?;
    Some(section_end_insert_idx(lines, start, level))
}


/// Append `text` (which may span lines) to a note so it lands at the end of
/// the section headed by `section`: after the section's last non-blank line,
/// before whatever follows. When no heading matches, the section is created
/// at the end of the note — `section` verbatim when it brings its own `#`
/// marks, as a `## ` heading otherwise — and the text follows it. A missing
/// file is created. Returns the index the text starts at.
pub fn append_to_section(path: &Path, section: &str, text: &str) -> io::Result<usize> {
    let _lock = lock_for_create(path)?;
    let existing = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let (out, idx) = append_to_section_in_text(&existing, section, text);
    atomic_write(path, &out)?;
    Ok(idx)
}

pub fn append_to_section_in_text(existing: &str, section: &str, text: &str) -> (String, usize) {
    let lines: Vec<&str> = existing.lines().collect();
    let Some(idx) = section_insert_idx(&lines, section) else {
        let heading = if section.trim_start().starts_with('#') {
            section.trim().to_string()
        } else {
            format!("## {}", section.trim())
        };
        let block = if existing.trim().is_empty() {
            format!("{heading}\n{text}")
        } else {
            format!("\n{heading}\n{text}")
        };
        let (out, idx) = append_line_in_text(existing, &block);
        return (out, idx + block.lines().count() - text.lines().count());
    };
    let crlf = existing.contains("\r\n");
    let ending = if crlf { "\r\n" } else { "\n" };
    let text = if crlf { text.replace('\n', "\r\n") } else { text.to_string() };
    let mut out = String::with_capacity(existing.len() + text.len() + 2);
    for (i, line) in lines.iter().enumerate() {
        if i == idx {
            out.push_str(&text);
            out.push_str(ending);
        }
        out.push_str(line);
        out.push_str(ending);
    }
    if idx == lines.len() {
        out.push_str(&text);
        out.push_str(ending);
    }
    if !existing.ends_with('\n') && !existing.is_empty() {
        while out.ends_with('\n') || out.ends_with('\r') {
            out.pop();
        }
    }
    (out, idx)
}

/// Where a section created by [`edit_section_in_text`] goes when the note
/// has no heading for it yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SectionPlace {
    /// After the last line of the note.
    End,
    /// Directly above the named heading.
    Before(String),
    /// After the last content line of the named heading's section.
    After(String),
}

/// What [`edit_section_in_text`] should do to the section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SectionEdit {
    /// The body under the heading becomes `body`; the heading line itself
    /// stays as written. With `create`, a missing section is added there.
    Replace { body: String, create: Option<SectionPlace> },
    /// The heading and its body go.
    Delete,
}

/// What happened to the section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SectionAction {
    /// The block already read exactly as requested; nothing to write.
    Unchanged,
    Replaced,
    Created,
    Deleted,
}

/// The result of a section edit: the new text and where the block sits in
/// it (`start..end` bytes, `line` the heading's 0-based line index). After a
/// delete, `start == end` marks where the block was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionChange {
    pub text: String,
    pub action: SectionAction,
    pub heading: String,
    pub line: usize,
    pub start: usize,
    pub end: usize,
}

/// Why a section edit could not be applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SectionMiss {
    /// No heading matches, and the edit did not ask to create one.
    Heading,
    /// The heading named by `Before`/`After` is not in the note.
    Anchor(String),
}

fn find_heading(lines: &[&str], heading: &str) -> Option<(usize, u8)> {
    let key = section_key(heading);
    if key.is_empty() {
        return None;
    }
    lines.iter().enumerate().find_map(|(i, l)| match crate::parse::parse_line(l) {
        crate::parse::Line::Heading { level, .. } if section_key(l) == key => Some((i, level)),
        _ => None,
    })
}

/// Rewrite one heading's block in `text` as a unit: the heading line through
/// the last content line before the next heading of the same or higher
/// level (or the end of the note). Trailing blank lines and rules belong to
/// the boundary and survive a replace; a delete takes them too, so no double
/// gap is left behind. The section is the first heading matching `heading`
/// (hashes, `==` highlights, and case ignored, like [`append_to_section`]).
/// A created heading is `heading` verbatim when it brings its own `#` marks,
/// `## heading` otherwise, set off by one blank line from its neighbours.
/// Line endings and the file's trailing-newline convention are preserved.
pub fn edit_section_in_text(
    text: &str,
    heading: &str,
    edit: &SectionEdit,
) -> Result<SectionChange, SectionMiss> {
    let lines: Vec<&str> = text.lines().collect();
    let crlf = text.contains("\r\n");
    let ending = if crlf { "\r\n" } else { "\n" };
    let found = find_heading(&lines, heading);
    let body_lines = |body: &str| -> Vec<String> {
        body.trim_matches(['\n', '\r'])
            .lines()
            .map(|l| l.trim_end_matches('\r').to_string())
            .collect()
    };
    // The block to write, the line it starts at, and how many lines it replaces.
    let (block, at, removed): (Vec<String>, usize, usize) = match (found, edit) {
        (Some((idx, level)), SectionEdit::Replace { body, .. }) => {
            let end = section_end_insert_idx(&lines, idx, level);
            let mut block = vec![lines[idx].to_string()];
            block.extend(body_lines(body));
            (block, idx, end - idx)
        }
        (Some((idx, level)), SectionEdit::Delete) => {
            let end = lines
                .iter()
                .enumerate()
                .skip(idx + 1)
                .find_map(|(i, l)| match crate::parse::parse_line(l) {
                    crate::parse::Line::Heading { level: lv, .. } if lv <= level => Some(i),
                    _ => None,
                })
                .unwrap_or(lines.len());
            (Vec::new(), idx, end - idx)
        }
        (None, SectionEdit::Delete) | (None, SectionEdit::Replace { create: None, .. }) => {
            return Err(SectionMiss::Heading);
        }
        (None, SectionEdit::Replace { body, create: Some(place) }) => {
            let heading_line = if heading.trim_start().starts_with('#') {
                heading.trim().to_string()
            } else {
                format!("## {}", heading.trim())
            };
            let at = match place {
                SectionPlace::End => lines.len(),
                SectionPlace::Before(anchor) => {
                    find_heading(&lines, anchor)
                        .ok_or_else(|| SectionMiss::Anchor(anchor.clone()))?
                        .0
                }
                SectionPlace::After(anchor) => {
                    let (i, lv) = find_heading(&lines, anchor)
                        .ok_or_else(|| SectionMiss::Anchor(anchor.clone()))?;
                    section_end_insert_idx(&lines, i, lv)
                }
            };
            let is_blank = |i: usize| lines.get(i).is_none_or(|l| l.trim().is_empty());
            let mut block = Vec::new();
            if at > 0 && !is_blank(at - 1) {
                block.push(String::new());
            }
            block.push(heading_line);
            block.extend(body_lines(body));
            if at < lines.len() && !is_blank(at) {
                block.push(String::new());
            }
            (block, at, 0)
        }
    };
    let creating = found.is_none();
    let unchanged = !creating
        && matches!(edit, SectionEdit::Replace { .. })
        && lines[at..at + removed].iter().copied().eq(block.iter().map(String::as_str));
    if unchanged {
        let start: usize = lines[..at].iter().map(|l| l.len() + ending.len()).sum();
        let end = start + block.iter().map(|l| l.len() + ending.len()).sum::<usize>();
        return Ok(SectionChange {
            text: text.to_string(),
            action: SectionAction::Unchanged,
            heading: lines[at].to_string(),
            line: at,
            start,
            end: end.min(text.len()),
        });
    }
    let mut out = String::with_capacity(text.len() + 64);
    let mut start = 0;
    let mut end = 0;
    let push_block = |out: &mut String, start: &mut usize, end: &mut usize| {
        *start = out.len();
        for b in &block {
            out.push_str(b);
            out.push_str(ending);
        }
        *end = out.len();
    };
    for (i, line) in lines.iter().enumerate() {
        if i == at {
            push_block(&mut out, &mut start, &mut end);
        }
        if i >= at && i < at + removed {
            continue;
        }
        out.push_str(line);
        out.push_str(ending);
    }
    if at >= lines.len() {
        push_block(&mut out, &mut start, &mut end);
    }
    if !text.ends_with('\n') && !text.is_empty() {
        while out.ends_with('\n') || out.ends_with('\r') {
            out.pop();
        }
        end = end.min(out.len());
    }
    let mut heading_line_idx = at;
    // A created block may be set off by spacer lines; the range reported is
    // the heading and body only, so it means the same thing as after a replace.
    if creating && block.first().is_some_and(|b| b.is_empty()) {
        heading_line_idx += 1;
        start += ending.len();
    }
    if creating && block.len() > 1 && block.last().is_some_and(|b| b.is_empty()) {
        end -= ending.len();
    }
    let action = if creating {
        SectionAction::Created
    } else if matches!(edit, SectionEdit::Delete) {
        SectionAction::Deleted
    } else {
        SectionAction::Replaced
    };
    let heading_text = match action {
        SectionAction::Deleted => lines[at].to_string(),
        _ => block.iter().find(|b| !b.is_empty()).cloned().unwrap_or_default(),
    };
    Ok(SectionChange {
        text: out,
        action,
        heading: heading_text,
        line: heading_line_idx,
        start,
        end: if action == SectionAction::Deleted { start } else { end },
    })
}

/// Apply [`edit_section_in_text`] to a note on disk: read, compute, and
/// write atomically only when something changes, so an unchanged block is
/// never rewritten (no sync churn, nothing to log). A missing file counts as
/// empty when the edit creates the section. The outer error is I/O; the
/// inner one is the section miss.
pub fn edit_section_on_disk(
    path: &Path,
    heading: &str,
    edit: &SectionEdit,
) -> io::Result<Result<SectionChange, SectionMiss>> {
    let _lock = lock_for_create(path)?;
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                && matches!(edit, SectionEdit::Replace { create: Some(_), .. }) =>
        {
            String::new()
        }
        Err(e) => return Err(e),
    };
    let change = match edit_section_in_text(&text, heading, edit) {
        Ok(change) => change,
        Err(miss) => return Ok(Err(miss)),
    };
    if change.action != SectionAction::Unchanged {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        atomic_write(path, &change.text)?;
    }
    Ok(Ok(change))
}

/// Insert `block` (which may span lines) at the very top of `date`'s daily
/// note, above everything already there. The file is created if the day has
/// none; a new today-or-future file is seeded from the daily template first
/// when `template_rule` applies, and the block still lands above the seeded
/// layout. Line-ending and trailing-newline conventions are preserved.
/// Returns the file written.
pub fn insert_block_at_top(
    root: &Path,
    date: NaiveDate,
    block: &str,
    template_rule: &str,
) -> io::Result<PathBuf> {
    let path = ensure_day_note(root, date, template_rule)?;
    let _lock = lock_for_create(&path)?;
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let crlf = text.contains("\r\n");
    let ending = if crlf { "\r\n" } else { "\n" };
    let block = if crlf { block.replace('\n', "\r\n") } else { block.to_string() };
    let mut out = String::with_capacity(block.len() + text.len() + 2);
    out.push_str(&block);
    out.push_str(ending);
    out.push_str(&text);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    atomic_write(&path, &out)?;
    Ok(path)
}

/// Insert `block` (which may span lines) at the end of the section owned by
/// the heading at `heading_line_idx`, verified against `expected` and found
/// again by content when the file changed underneath us — but only when the
/// match is unambiguous, like every other line edit here. The block lands
/// after the section's last content line, before trailing blank lines or
/// rules. Returns the line index the block starts at; `Ok(None)` when the
/// heading is gone or ambiguous and nothing was written.
pub fn insert_block_under_heading(
    path: &Path,
    heading_line_idx: usize,
    expected: &str,
    block: &str,
) -> io::Result<Option<usize>> {
    let _lock = NoteLock::acquire(path)?;
    let text = fs::read_to_string(path)?;
    let lines: Vec<&str> = text.lines().collect();
    let idx = if lines.get(heading_line_idx).is_some_and(|l| *l == expected) {
        heading_line_idx
    } else {
        let mut matches = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| **l == expected)
            .map(|(i, _)| i);
        let Some(only) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() {
            return Ok(None);
        }
        only
    };
    let crate::parse::Line::Heading { level, .. } = crate::parse::parse_line(lines[idx]) else {
        return Ok(None);
    };
    let insert = section_end_insert_idx(&lines, idx, level);
    let crlf = text.contains("\r\n");
    let ending = if crlf { "\r\n" } else { "\n" };
    let block = if crlf { block.replace('\n', "\r\n") } else { block.to_string() };
    let mut out = String::with_capacity(text.len() + block.len() + 2);
    for (i, line) in lines.iter().enumerate() {
        if i == insert {
            out.push_str(&block);
            out.push_str(ending);
        }
        out.push_str(line);
        out.push_str(ending);
    }
    if insert == lines.len() {
        out.push_str(&block);
        out.push_str(ending);
    }
    if !text.ends_with('\n') && !text.is_empty() {
        while out.ends_with('\n') || out.ends_with('\r') {
            out.pop();
        }
    }
    atomic_write(path, &out)?;
    Ok(Some(insert))
}

/// Replace two adjacent lines with one `replacement` line. The pair is
/// verified (or found again, requiring a unique match) by content like
/// [`edit_line_in_text`]; `None` when the adjacent pair no longer exists or
/// is ambiguous. Returns the new text and the index the pair was found at.
fn join_lines_in_text(
    text: &str,
    first_idx: usize,
    expected_first: &str,
    expected_second: &str,
    replacement: &str,
) -> Option<(String, usize)> {
    fn content(seg: &str) -> &str {
        let s = seg.strip_suffix('\n').unwrap_or(seg);
        s.strip_suffix('\r').unwrap_or(s)
    }
    let segs: Vec<&str> = text.split_inclusive('\n').collect();
    let pair_at = |i: usize| {
        segs.get(i).is_some_and(|s| content(s) == expected_first)
            && segs.get(i + 1).is_some_and(|s| content(s) == expected_second)
    };
    let idx = if pair_at(first_idx) {
        first_idx
    } else {
        let mut matches = (0..segs.len().saturating_sub(1)).filter(|&i| pair_at(i));
        let only = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        only
    };
    let second = segs[idx + 1];
    let ending = &second[content(second).len()..];
    let mut out = String::with_capacity(text.len());
    for (i, seg) in segs.iter().enumerate() {
        if i == idx {
            out.push_str(replacement);
            out.push_str(ending);
        } else if i != idx + 1 {
            out.push_str(seg);
        }
    }
    Some((out, idx))
}

/// Join two adjacent lines of a note into `replacement`, atomically. Returns
/// the index the pair was found at, `None` when the pair is gone from the
/// file (or matched more than once) and nothing was written.
pub fn join_lines_on_disk(
    path: &Path,
    first_idx: usize,
    expected_first: &str,
    expected_second: &str,
    replacement: &str,
) -> io::Result<Option<usize>> {
    let _lock = NoteLock::acquire(path)?;
    let text = fs::read_to_string(path)?;
    let Some((new_text, idx)) =
        join_lines_in_text(&text, first_idx, expected_first, expected_second, replacement)
    else {
        return Ok(None);
    };
    atomic_write(path, &new_text)?;
    Ok(Some(idx))
}

/// Move the line at `from_idx` so it sits before the line currently at
/// `before_idx` (`before_idx` at or past the end moves it to the end). The
/// moved line is verified (or relocated to a unique content match) like
/// every other edit; `None` when it is gone or ambiguous and nothing was
/// written. Returns the index the line landed on.
pub fn move_line_on_disk(
    path: &Path,
    from_idx: usize,
    expected: &str,
    before_idx: usize,
) -> io::Result<Option<usize>> {
    let _lock = NoteLock::acquire(path)?;
    let text = fs::read_to_string(path)?;
    let lines: Vec<&str> = text.lines().collect();
    let from = if lines.get(from_idx).is_some_and(|l| *l == expected) {
        from_idx
    } else {
        let mut matches = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| **l == expected)
            .map(|(i, _)| i);
        let Some(only) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() {
            return Ok(None);
        }
        only
    };
    let mut order: Vec<&str> = lines.clone();
    let moved = order.remove(from);
    let mut target = before_idx.min(lines.len());
    if target > from {
        target -= 1;
    }
    if target == from {
        return Ok(Some(from));
    }
    order.insert(target, moved);
    let ending = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = order.join(ending);
    if text.ends_with('\n') {
        out.push_str(ending);
    }
    atomic_write(path, &out)?;
    Ok(Some(target))
}

/// Set the due date of the open task at `line_idx`, rewriting (or adding)
/// its `>date` token. Same relocation and staleness contract as
/// [`toggle_task_on_disk`]; atomic write. Returns whether a change was
/// applied — `false` also covers the task already being due that day.
pub fn reschedule_task_on_disk(
    path: &Path,
    line_idx: usize,
    expected: &str,
    due: NaiveDate,
) -> io::Result<bool> {
    let _lock = NoteLock::acquire(path)?;
    let text = fs::read_to_string(path)?;
    let Some((new_text, _)) = edit_line_in_text(&text, line_idx, expected, |line| {
        crate::tasks::reschedule_task_line(line, due)
    }) else {
        return Ok(false);
    };
    atomic_write(path, &new_text)?;
    Ok(true)
}

/// Toggle a task in a note on disk. The file is re-read fresh so a change made
/// since it was rendered is never clobbered: the single-line edit is re-applied
/// against current content, and if the line no longer exists nothing is
/// written. The write is atomic (temp file + rename). Returns whether a
/// change was applied.
pub fn toggle_task_on_disk(path: &Path, line_idx: usize, expected: &str) -> io::Result<bool> {
    let _lock = NoteLock::acquire(path)?;
    let text = fs::read_to_string(path)?;
    let Some(new_text) = toggle_task_in_text(&text, line_idx, expected) else {
        return Ok(false);
    };
    atomic_write(path, &new_text)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ScratchRoot;

    #[test]
    fn text_save_merges_external_edits_and_preserves_conflicts() {
        let root = ScratchRoot::new("text-save");
        let base = "first = 1;\n\nsecond = 1;\n";
        let path = root.write("Notes/example.rs", "first = 2;\n\nsecond = 1;\n");
        let saved = save_text(&path, base, "first = 1;\n\nsecond = 2;\n").unwrap();
        assert_eq!(saved.text, "first = 2;\n\nsecond = 2;\n");
        assert!(saved.conflict_copy.is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), saved.text);
        let local = "first = 3;\n\nsecond = 1;\n";
        let saved = save_text(&path, base, local).unwrap();
        assert_eq!(fs::read_to_string(saved.conflict_copy.unwrap()).unwrap(), local);
        assert_eq!(fs::read_to_string(path).unwrap(), "first = 2;\n\nsecond = 2;\n");
    }

    #[test]
    fn text_save_keeps_crlf_and_refuses_an_unreadable_original() {
        let root = ScratchRoot::new("text-save-crlf");
        let path = root.write("Notes/example.txt", "first\r\nremote\r\n");
        let saved = save_text(&path, "first\r\n", "first\r\nlocal").unwrap();
        assert_eq!(saved.text, "first\r\nremote\r\nlocal");
        fs::write(&path, [0xff]).unwrap();
        assert!(save_text(&path, "first", "local").is_err());
        assert_eq!(fs::read(path).unwrap(), [0xff]);
    }

    #[test]
    fn the_phone_save_keeps_both_insertions_and_the_desktop_save_is_unchanged() {
        let root = ScratchRoot::new("text-save-keep-both");
        let base = "### Daily Notes\nMorning walk\n";
        let disk = "### Daily Notes\nMorning walk\nFrom the desk\nStand-up at ten\n";
        let local = "### Daily Notes\nMorning walk\nStand-up at ten\nBought stamps\n";
        let path = root.write("Calendar/20261110.md", disk);
        let saved = save_note_text(&path, base, local).unwrap();
        assert_eq!(saved.text, "### Daily Notes\nMorning walk\nFrom the desk\nStand-up at ten\nBought stamps\n");
        assert!(saved.conflict_copy.is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), saved.text);

        let path = root.write("Calendar/20261111.md", disk);
        let saved = save_text(&path, base, local).unwrap();
        assert_eq!(saved.text, crate::merge3(base, disk, local).text);
    }

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).expect("valid date")
    }

    #[test]
    fn toggle_in_text_tracks_moved_lines() {
        let text = "# Day\n* one\n* two\n";
        // Straightforward: index matches.
        assert_eq!(
            toggle_task_in_text(text, 2, "* two").as_deref(),
            Some("# Day\n* one\n* [x] two\n")
        );
        // A line was inserted above since render: found again by content.
        let shifted = "# Day\nnew line\n* one\n* two\n";
        assert_eq!(
            toggle_task_in_text(shifted, 2, "* two").as_deref(),
            Some("# Day\nnew line\n* one\n* [x] two\n")
        );
        // The line is gone: nothing is written.
        assert_eq!(toggle_task_in_text("# Day\n* other\n", 1, "* two"), None);
        // No trailing newline is preserved as-is.
        assert_eq!(
            toggle_task_in_text("* one", 0, "* one").as_deref(),
            Some("* [x] one")
        );
    }

    #[test]
    fn remove_line_verifies_relocates_and_keeps_endings() {
        let root = ScratchRoot::new("remove");
        let path = root.write("Calendar/20260805.md", "# Day\n* one\n* two\n* three\n");
        // Straightforward: index matches, line and its ending go together.
        assert_eq!(remove_line_on_disk(&path, 2, "* two").expect("io"), Some(2));
        assert_eq!(fs::read_to_string(&path).expect("read"), "# Day\n* one\n* three\n");
        // The file changed since render: relocated by content.
        assert_eq!(remove_line_on_disk(&path, 5, "* one").expect("io"), Some(1));
        assert_eq!(fs::read_to_string(&path).expect("read"), "# Day\n* three\n");
        // Gone: nothing written.
        assert_eq!(remove_line_on_disk(&path, 0, "* one").expect("io"), None);
        // Ambiguous (two identical lines, wrong index): nothing written.
        let dup = root.write("Calendar/20260806.md", "* same\ntext\n* same\n");
        assert_eq!(remove_line_on_disk(&dup, 1, "* same").expect("io"), None);
        assert_eq!(fs::read_to_string(&dup).expect("read"), "* same\ntext\n* same\n");
        // Removing the last line of a no-trailing-newline file keeps that
        // convention rather than leaving a dangling ending.
        let bare = root.write("Notes/Bare.md", "* one\n* two");
        assert_eq!(remove_line_on_disk(&bare, 1, "* two").expect("io"), Some(1));
        assert_eq!(fs::read_to_string(&bare).expect("read"), "* one");
    }

    #[test]
    fn section_appends_land_at_section_end() {
        let root = ScratchRoot::new("section");
        let path = root.write(
            "Calendar/20260805.md",
            "### ==Todays Tasks==\n* one\n\n---\n### ==Daily Notes==\nprose\n",
        );
        // Highlight markers, hashes, and case are all ignored when matching.
        assert_eq!(append_to_section(&path, "todays tasks", "* two").expect("io"), 2);
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "### ==Todays Tasks==\n* one\n* two\n\n---\n### ==Daily Notes==\nprose\n"
        );
        // The last section runs to the end of the file.
        append_to_section(&path, "Daily Notes", "more prose").expect("io");
        assert!(fs::read_to_string(&path).expect("read").ends_with("prose\nmore prose\n"));
        // No matching heading: the section is created at the end, `#` marks
        // taken verbatim when given, `## ` otherwise.
        append_to_section(&path, "## PM", "* [ ] Capture: a thing").expect("io");
        let text = fs::read_to_string(&path).expect("read");
        assert!(text.ends_with("more prose\n\n## PM\n* [ ] Capture: a thing\n"));
        append_to_section(&path, "PM", "* another").expect("io");
        assert!(fs::read_to_string(&path).expect("read").ends_with("## PM\n* [ ] Capture: a thing\n* another\n"));
        // A brand-new file starts with the heading, no leading blank.
        let fresh = root.0.join("Notes/Fresh.md");
        append_to_section(&fresh, "Log", "first").expect("io");
        assert_eq!(fs::read_to_string(&fresh).expect("read"), "## Log\nfirst\n");
    }

    #[test]
    fn section_scope_respects_heading_levels() {
        // A deeper heading does not end the section; an equal or higher one does.
        let lines: Vec<&str> =
            vec!["## PM", "line", "#### Prep", "ask", "", "## Later", "x"];
        assert_eq!(section_insert_idx(&lines, "PM"), Some(4));
        assert_eq!(section_insert_idx(&lines, "Prep"), Some(4));
        assert_eq!(section_insert_idx(&lines, "Later"), Some(7));
        assert_eq!(section_insert_idx(&lines, "missing"), None);
        // An empty section inserts directly after its heading.
        let empty: Vec<&str> = vec!["## A", "## B", "text"];
        assert_eq!(section_insert_idx(&empty, "A"), Some(1));
    }

    #[test]
    fn section_edit_replaces_one_block_and_keeps_the_gap() {
        let text = "### Tasks\n* one\n\n### ==Seat==\n- old a\n- old b\n\n### Local Agent\n- theirs\n";
        let edit = SectionEdit::Replace { body: "- new a\n".into(), create: None };
        let change = edit_section_in_text(text, "seat", &edit).expect("found");
        assert_eq!(change.action, SectionAction::Replaced);
        assert_eq!(change.text, "### Tasks\n* one\n\n### ==Seat==\n- new a\n\n### Local Agent\n- theirs\n");
        assert_eq!(change.heading, "### ==Seat==");
        assert_eq!(change.line, 3);
        assert_eq!(&change.text[change.start..change.end], "### ==Seat==\n- new a\n");
        // Same body again: nothing to write.
        let again = edit_section_in_text(&change.text, "### Seat", &SectionEdit::Replace { body: "- new a".into(), create: None })
            .expect("found");
        assert_eq!(again.action, SectionAction::Unchanged);
        assert_eq!(again.text, change.text);
        assert_eq!(&again.text[again.start..again.end], "### ==Seat==\n- new a\n");
        // A deeper heading is part of the block; the last section runs to the end.
        let nested = "## A\n#### Sub\nx\n## B\ny";
        let c = edit_section_in_text(nested, "A", &SectionEdit::Replace { body: "z".into(), create: None }).expect("found");
        assert_eq!(c.text, "## A\nz\n## B\ny");
        let c = edit_section_in_text(nested, "B", &SectionEdit::Replace { body: "".into(), create: None }).expect("found");
        assert_eq!(c.text, "## A\n#### Sub\nx\n## B");
    }

    #[test]
    fn section_edit_creates_before_after_or_at_end() {
        let text = "### Tasks\n* one\n\n### Local Agent\n- theirs\n";
        let before = SectionEdit::Replace {
            body: "- a".into(),
            create: Some(SectionPlace::Before("local agent".into())),
        };
        let c = edit_section_in_text(text, "### Seat", &before).expect("placed");
        assert_eq!(c.action, SectionAction::Created);
        assert_eq!(c.text, "### Tasks\n* one\n\n### Seat\n- a\n\n### Local Agent\n- theirs\n");
        assert_eq!(c.line, 3);
        assert_eq!(&c.text[c.start..c.end], "### Seat\n- a\n");
        let after = SectionEdit::Replace { body: "- a".into(), create: Some(SectionPlace::After("Tasks".into())) };
        let c = edit_section_in_text(text, "Seat", &after).expect("placed");
        assert_eq!(c.text, "### Tasks\n* one\n\n## Seat\n- a\n\n### Local Agent\n- theirs\n");
        assert_eq!(c.line, 3);
        let at_end = SectionEdit::Replace { body: "- a".into(), create: Some(SectionPlace::End) };
        let c = edit_section_in_text(text, "### Seat", &at_end).expect("placed");
        assert_eq!(c.text, "### Tasks\n* one\n\n### Local Agent\n- theirs\n\n### Seat\n- a\n");
        assert_eq!(c.line, 6);
        assert_eq!(&c.text[c.start..c.end], "### Seat\n- a\n");
        // An empty note gets just the block.
        let c = edit_section_in_text("", "### Seat", &at_end).expect("placed");
        assert_eq!(c.text, "### Seat\n- a\n");
        // A missing anchor or a missing heading without create is a miss.
        let missing = SectionEdit::Replace { body: "x".into(), create: Some(SectionPlace::Before("Nope".into())) };
        assert_eq!(edit_section_in_text(text, "Seat", &missing), Err(SectionMiss::Anchor("Nope".into())));
        let plain = SectionEdit::Replace { body: "x".into(), create: None };
        assert_eq!(edit_section_in_text(text, "Seat", &plain), Err(SectionMiss::Heading));
    }

    #[test]
    fn section_edit_deletes_the_block_with_its_gap() {
        let text = "### Tasks\n* one\n\n### Seat\n- a\n\n### Local Agent\n- theirs\n";
        let c = edit_section_in_text(text, "seat", &SectionEdit::Delete).expect("found");
        assert_eq!(c.action, SectionAction::Deleted);
        assert_eq!(c.text, "### Tasks\n* one\n\n### Local Agent\n- theirs\n");
        assert_eq!(c.heading, "### Seat");
        assert_eq!((c.line, c.start, c.end), (3, 17, 17));
        let c = edit_section_in_text(text, "Local Agent", &SectionEdit::Delete).expect("found");
        assert_eq!(c.text, "### Tasks\n* one\n\n### Seat\n- a\n\n");
        assert_eq!(edit_section_in_text(text, "Nope", &SectionEdit::Delete), Err(SectionMiss::Heading));
        // CRLF files stay CRLF.
        let crlf = "## A\r\nx\r\n\r\n## B\r\ny\r\n";
        let c = edit_section_in_text(crlf, "A", &SectionEdit::Replace { body: "p\nq".into(), create: None }).expect("found");
        assert_eq!(c.text, "## A\r\np\r\nq\r\n\r\n## B\r\ny\r\n");
    }

    #[test]
    fn section_edit_on_disk_writes_only_when_changed() {
        let root = ScratchRoot::new("section-disk");
        let path = root.write("Calendar/20260921.md", "### Tasks\n* one\n\n### Local Agent\n- theirs\n");
        let edit = SectionEdit::Replace {
            body: "- Working on: x".into(),
            create: Some(SectionPlace::Before("Local Agent".into())),
        };
        let c = edit_section_on_disk(&path, "### Seat", &edit).expect("io").expect("placed");
        assert_eq!(c.action, SectionAction::Created);
        let written = fs::read_to_string(&path).expect("read");
        assert_eq!(written, "### Tasks\n* one\n\n### Seat\n- Working on: x\n\n### Local Agent\n- theirs\n");
        let before = fs::metadata(&path).expect("meta").modified().expect("mtime");
        let c = edit_section_on_disk(&path, "Seat", &edit).expect("io").expect("found");
        assert_eq!(c.action, SectionAction::Unchanged);
        assert_eq!(fs::metadata(&path).expect("meta").modified().expect("mtime"), before);
        // A missing file is created when the edit creates the section.
        let fresh = root.0.join("Notes/Fresh.md");
        let c = edit_section_on_disk(&fresh, "Log", &SectionEdit::Replace { body: "first".into(), create: Some(SectionPlace::End) })
            .expect("io")
            .expect("placed");
        assert_eq!(c.action, SectionAction::Created);
        assert_eq!(fs::read_to_string(&fresh).expect("read"), "## Log\nfirst\n");
        // A missing file without create is an I/O error, not a silent miss.
        assert!(edit_section_on_disk(&root.0.join("Notes/None.md"), "Log", &SectionEdit::Delete).is_err());
    }

    #[test]
    fn trash_note_moves_and_numbers_collisions() {
        let root = ScratchRoot::new("trash");
        let a = root.write("Notes/Ideas.md", "# Ideas\nfirst\n");
        let dest = trash_note(&root.0, &a).expect("trash");
        assert_eq!(dest, root.0.join("Notes/@Trash/Ideas.md"));
        assert!(!a.exists());
        assert_eq!(fs::read_to_string(&dest).expect("read"), "# Ideas\nfirst\n");

        // A second note of the same name lands beside it, numbered.
        let b = root.write("Notes/Projects/Ideas.md", "# Ideas\nsecond\n");
        let dest2 = trash_note(&root.0, &b).expect("trash");
        assert_eq!(dest2, root.0.join("Notes/@Trash/Ideas 2.md"));
        assert_eq!(fs::read_to_string(&dest).expect("read"), "# Ideas\nfirst\n");

        // Trashing from the trash is refused.
        assert!(trash_note(&root.0, &dest).is_err());
    }

    #[test]
    fn adopt_conflict_copy_trashes_note_and_takes_its_place() {
        let root = ScratchRoot::new("adopt-conflict");
        let note = root.write("Calendar/20260811.md", "* carried\n");
        let copy = root.write(
            "Calendar/20260811.sync-conflict-20260812-084345-IPHONE.md",
            "* stale\n",
        );
        adopt_conflict_copy(&root.0, &note, &copy).expect("adopt");
        assert_eq!(fs::read_to_string(&note).expect("read"), "* stale\n");
        assert!(!copy.exists());
        // The losing version is recoverable from the trash.
        let trashed = root.0.join("Notes/@Trash/20260811.md");
        assert_eq!(fs::read_to_string(&trashed).expect("read"), "* carried\n");
    }

    #[test]
    fn adopt_conflict_copy_recreates_a_vanished_note() {
        let root = ScratchRoot::new("adopt-vanished");
        let copy = root.write(
            "Calendar/20260811.sync-conflict-20260812-084345-IPHONE.md",
            "* only version\n",
        );
        let note = root.0.join("Calendar/20260811.md");
        adopt_conflict_copy(&root.0, &note, &copy).expect("adopt");
        assert_eq!(fs::read_to_string(&note).expect("read"), "* only version\n");
        assert!(!copy.exists());
    }

    #[test]
    fn rename_note_preserves_extension_and_refuses_overwrite() {
        let root = ScratchRoot::new("rename");
        let a = root.write("Notes/Old.txt", "# Old\n");
        let dest = rename_note(&a, "New").expect("rename");
        assert_eq!(dest, root.0.join("Notes/New.txt"));
        assert!(!a.exists());

        // The target name is taken: nothing moves.
        let b = root.write("Notes/Other.txt", "other\n");
        assert!(rename_note(&b, "New").is_err());
        assert!(b.exists());

        // Bad stems are refused before touching the disk.
        for bad in ["", "  ", "a/b", ".hidden", "@Trash"] {
            assert!(rename_note(&dest, bad).is_err(), "stem {bad:?} should fail");
        }
        // Renaming to the same name is a quiet no-op.
        assert_eq!(rename_note(&dest, "New").expect("noop"), dest);
    }

    #[test]
    fn move_note_relocates_and_guards() {
        let root = ScratchRoot::new("movenote");
        let notes_dir = root.0.join("Notes");
        let note = root.write("Notes/Ideas.md", "# Ideas\n");
        let sub = root.0.join("Notes/Project");
        fs::create_dir_all(&sub).expect("mkdir");

        // A plain move keeps the filename (so the title and wiki links hold).
        let dest = move_note(&note, &sub).expect("move");
        assert_eq!(dest, sub.join("Ideas.md"));
        assert!(!note.exists());
        assert_eq!(fs::read_to_string(&dest).expect("read"), "# Ideas\n");

        // A name already taken at the target is refused; nothing moves.
        let clash = root.write("Notes/Ideas.md", "# Other\n");
        assert!(move_note(&clash, &sub).is_err());
        assert!(clash.exists());
        assert_eq!(fs::read_to_string(&dest).expect("read"), "# Ideas\n");

        // A folder can't be moved inside itself or a descendant.
        let parent = root.0.join("Notes/A");
        let child = root.0.join("Notes/A/B");
        fs::create_dir_all(&child).expect("mkdir");
        assert!(move_note(&parent, &child).is_err());
        assert!(parent.exists());

        // A move into the item's own folder is a quiet no-op.
        assert_eq!(move_note(&clash, &notes_dir).expect("noop"), clash);
    }

    #[test]
    fn new_note_in_seeds_title_and_keeps_existing() {
        let root = ScratchRoot::new("newnote");
        let dir = root.0.join("Notes");
        let path = new_note_in(&dir, " Meeting Notes ").expect("create");
        assert_eq!(path, dir.join("Meeting Notes.md"));
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "# Meeting Notes\n"
        );
        // Creating again never overwrites what's there.
        fs::write(&path, "real content\n").expect("write");
        let again = new_note_in(&dir, "Meeting Notes").expect("existing");
        assert_eq!(again, path);
        assert_eq!(fs::read_to_string(&path).expect("read"), "real content\n");
    }

    #[test]
    fn untitled_note_picks_a_free_name() {
        let root = ScratchRoot::new("untitled");
        let dir = root.0.join("Notes");
        let first = new_untitled_note_in(&dir).expect("create");
        assert_eq!(first, dir.join("Untitled.md"));
        assert_eq!(fs::read_to_string(&first).expect("read"), "# \n");
        // A second one steps to a numbered name rather than colliding.
        let second = new_untitled_note_in(&dir).expect("create");
        assert_eq!(second, dir.join("Untitled 2.md"));
    }

    #[test]
    fn untitled_stems_are_recognised() {
        for good in ["Untitled", "Untitled 2", "Untitled 10"] {
            assert!(is_untitled_stem(good), "{good:?} should count as untitled");
        }
        for bad in ["Groceries", "Untitled2", "Untitled x", "untitled", "Untitled ", "Untitled 2b"] {
            assert!(!is_untitled_stem(bad), "{bad:?} should not count as untitled");
        }
    }

    #[test]
    fn title_stem_follows_first_heading() {
        assert_eq!(note_title_stem("# Groceries\nmilk\n").as_deref(), Some("Groceries"));
        assert_eq!(note_title_stem("\n\n##  Weekly Plan \n").as_deref(), Some("Weekly Plan"));
        // Path separators and colons are made filename-safe.
        assert_eq!(note_title_stem("# Meeting: A/B\n").as_deref(), Some("Meeting- A-B"));
        // A leading '@' (NotePlan's special prefix) is trimmed off.
        assert_eq!(note_title_stem("# @Home\n").as_deref(), Some("Home"));
        // No usable title: empty heading, a non-heading first line, or a
        // tag-like "#word" with no space after the hashes.
        assert_eq!(note_title_stem("# \nbody\n"), None);
        assert_eq!(note_title_stem("just text\n"), None);
        assert_eq!(note_title_stem("#project first\n"), None);
    }

    #[test]
    fn reschedule_on_disk_relocates_and_verifies() {
        let root = ScratchRoot::new("resched");
        let path = root.write("Calendar/20260805.md", "# Day\n* pay >2026-08-09\n* other\n");
        let due = chrono::NaiveDate::from_ymd_opt(2026, 8, 20).expect("valid");

        // Line moved since render: relocated by content and rewritten.
        assert!(reschedule_task_on_disk(&path, 3, "* pay >2026-08-09", due).expect("io"));
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "# Day\n* pay >2026-08-20\n* other\n"
        );
        // The expected line is gone: nothing is written.
        assert!(!reschedule_task_on_disk(&path, 1, "* pay >2026-08-09", due).expect("io"));
        // Already due that day: reported as no change.
        assert!(!reschedule_task_on_disk(&path, 1, "* pay >2026-08-20", due).expect("io"));
    }

    #[test]
    fn edit_line_replaces_and_splits() {
        let text = "# Day\n* one\n* two\n";
        assert_eq!(
            edit_line_in_text(text, 1, "* one", |_| Some("* one edited".into())),
            Some(("# Day\n* one edited\n* two\n".into(), 1))
        );
        // A replacement containing a newline splits the line in place.
        assert_eq!(
            edit_line_in_text(text, 1, "* one", |_| Some("* one\n* [ ] ".into())),
            Some(("# Day\n* one\n* [ ] \n* two\n".into(), 1))
        );
        // Vanished line: no edit.
        assert_eq!(edit_line_in_text(text, 1, "* gone", |_| Some("x".into())), None);
    }

    #[test]
    fn edit_line_relocation_is_unique_or_nothing() {
        // The file shifted and the line matches exactly once: relocated, and
        // the caller learns the resolved index.
        let shifted = "new\n# Day\n* one\n* two\n";
        assert_eq!(
            edit_line_in_text(shifted, 1, "* one", |_| Some("* one!".into())),
            Some(("new\n# Day\n* one!\n* two\n".into(), 2))
        );
        // The line moved AND has duplicates (blank lines are the everyday
        // case): the right one cannot be known, so nothing is edited.
        let dupes = "x\ntext\n\nmore\n\nend\n";
        assert_eq!(edit_line_in_text(dupes, 1, "", |_| Some("typed".into())), None);
        // A duplicate elsewhere is fine while the index still matches.
        assert_eq!(
            edit_line_in_text(dupes, 2, "", |_| Some("typed".into())),
            Some(("x\ntext\ntyped\nmore\n\nend\n".into(), 2))
        );
    }

    #[test]
    fn join_lines() {
        let text = "# Day\n* one\n* two\n* three\n";
        // Straightforward adjacent pair.
        assert_eq!(
            join_lines_in_text(text, 1, "* one", "* two", "* onetwo"),
            Some(("# Day\n* onetwo\n* three\n".into(), 1))
        );
        // Pair moved since render: found again by content, index resolved.
        let shifted = "new\n# Day\n* one\n* two\n* three\n";
        assert_eq!(
            join_lines_in_text(shifted, 1, "* one", "* two", "* onetwo"),
            Some(("new\n# Day\n* onetwo\n* three\n".into(), 2))
        );
        // Second line changed underneath: nothing is written.
        assert_eq!(join_lines_in_text(text, 1, "* one", "* other", "x"), None);
        // The pair moved and appears twice: ambiguous, nothing is written.
        let twice = "pad\n* a\n* b\npad\n* a\n* b\n";
        assert_eq!(join_lines_in_text(twice, 0, "* a", "* b", "* ab"), None);
        // Joining the last pair with no trailing newline keeps it that way.
        assert_eq!(
            join_lines_in_text("* a\n* b", 0, "* a", "* b", "* ab"),
            Some(("* ab".into(), 0))
        );
    }

    #[test]
    fn move_line_reorders() {
        let root = ScratchRoot::new("move");
        let path = root.write("Calendar/20260807.md", "# Day\n* one\n* two\n* three\n");
        // Move "one" below "two" (before "three").
        assert_eq!(move_line_on_disk(&path, 1, "* one", 3).expect("io"), Some(2));
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "# Day\n* two\n* one\n* three\n"
        );
        // Move "three" to the very top.
        assert_eq!(move_line_on_disk(&path, 3, "* three", 0).expect("io"), Some(0));
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "* three\n# Day\n* two\n* one\n"
        );
        // Past-the-end target moves to the end.
        assert_eq!(move_line_on_disk(&path, 0, "* three", 99).expect("io"), Some(3));
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "# Day\n* two\n* one\n* three\n"
        );
        // Dropping a line onto itself writes nothing and keeps its index.
        assert_eq!(move_line_on_disk(&path, 1, "* two", 1).expect("io"), Some(1));
        // The line shifted since render: relocated by unique content.
        assert_eq!(move_line_on_disk(&path, 0, "* one", 0).expect("io"), Some(0));
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "* one\n# Day\n* two\n* three\n"
        );
        // Gone or ambiguous: nothing is written.
        assert_eq!(move_line_on_disk(&path, 0, "* gone", 2).expect("io"), None);
        let dupes = root.write("Notes/Dupes.md", "* a\n\nx\n\n* b\n");
        assert_eq!(move_line_on_disk(&dupes, 0, "", 4).expect("io"), None);
        // No trailing newline stays that way.
        let bare = root.write("Notes/Bare.md", "one\ntwo");
        assert_eq!(move_line_on_disk(&bare, 1, "two", 0).expect("io"), Some(0));
        assert_eq!(fs::read_to_string(&bare).expect("read"), "two\none");
    }

    #[test]
    fn create_note_never_clobbers() {
        let root = ScratchRoot::new("create");
        let path = root.write("Notes/Existing.md", "# a year of notes\n");

        assert!(!create_note_if_absent(&path, "# Existing\n").expect("io"));
        assert_eq!(fs::read_to_string(&path).expect("read"), "# a year of notes\n");

        let fresh = root.0.join("Notes/Fresh.md");
        assert!(create_note_if_absent(&fresh, "# Fresh\n").expect("io"));
        assert_eq!(fs::read_to_string(&fresh).expect("read"), "# Fresh\n");
    }

    #[test]
    fn append_line_rereads_the_file() {
        let root = ScratchRoot::new("append");
        // The file grew after our snapshot was taken; the append must land
        // after the line another writer added, clobbering nothing.
        let path = root.write("Calendar/20260807.md", "* ours\n* theirs\n");
        assert_eq!(append_line(&path, "* typed").expect("io"), 2);
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "* ours\n* theirs\n* typed\n"
        );
        // A file with no trailing newline keeps its convention.
        let bare = root.write("Notes/Bare.md", "one");
        assert_eq!(append_line(&bare, "two").expect("io"), 1);
        assert_eq!(fs::read_to_string(&bare).expect("read"), "one\ntwo");
        // A missing file is created.
        let fresh = root.0.join("Calendar/20260808.md");
        assert_eq!(append_line(&fresh, "* first").expect("io"), 0);
        assert_eq!(fs::read_to_string(&fresh).expect("read"), "* first\n");
    }

    #[test]
    fn capture_appends_or_skips() {
        let root = ScratchRoot::new("capture");
        let date = chrono::NaiveDate::from_ymd_opt(2026, 8, 7).expect("valid");
        // Blank input writes nothing at all.
        assert_eq!(capture(&root.0, date, "   ", "always").expect("io"), None);
        assert!(!root.0.join("Calendar/20260807.md").exists());
        // Real input lands as an open task.
        let path = capture(&root.0, date, "call the bank", "always").expect("io").expect("written");
        assert_eq!(fs::read_to_string(&path).expect("read"), "* call the bank\n");
    }

    #[test]
    fn capture_seeds_new_days_from_template() {
        let root = ScratchRoot::new("capture-seed");
        root.write("Notes/@Templates/Daily.md", "### Tasks\n\n### Notes\n");
        // A capture into a brand-new future day lands under the template.
        let future = Local::now().date_naive() + chrono::Days::new(1);
        let path = capture(&root.0, future, "pack bags", "always").expect("io").expect("written");
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "### Tasks\n\n### Notes\n* pack bags\n"
        );
        // A past day is never dressed up with today's template.
        let past = chrono::NaiveDate::from_ymd_opt(2020, 1, 2).expect("valid");
        let past_path = capture(&root.0, past, "old note", "always").expect("io").expect("written");
        assert_eq!(fs::read_to_string(&past_path).expect("read"), "* old note\n");
    }

    #[test]
    fn capture_respects_the_template_rule() {
        use chrono::Datelike as _;
        let root = ScratchRoot::new("capture-rule");
        root.write("Notes/@Templates/Daily.md", "### Tasks\n");
        let today = Local::now().date_naive();
        // Under "off" no day is seeded, template file or not.
        let path = capture(&root.0, today, "plain day", "off").expect("io").expect("written");
        assert_eq!(fs::read_to_string(&path).expect("read"), "* plain day\n");
        // Under "weekdays" the next Saturday goes unseeded but the next
        // Monday is dressed — the same days the app's day view would seed.
        let mut day = today + chrono::Days::new(1);
        let (saturday, monday) = loop {
            if day.weekday() == chrono::Weekday::Sat {
                break (day, day + chrono::Days::new(2));
            }
            day = day + chrono::Days::new(1);
        };
        let sat_path =
            capture(&root.0, saturday, "mow the lawn", "weekdays").expect("io").expect("written");
        assert_eq!(fs::read_to_string(&sat_path).expect("read"), "* mow the lawn\n");
        let mon_path =
            capture(&root.0, monday, "stand-up", "weekdays").expect("io").expect("written");
        assert_eq!(fs::read_to_string(&mon_path).expect("read"), "### Tasks\n* stand-up\n");
    }

    #[test]
    fn insert_block_at_line_places_and_clamps() {
        let root = ScratchRoot::new("insert-at-line");
        let path = root.write("Calendar/20260805.md", "# Day\n* a\n* b\n");
        insert_block_at_line(&path, 2, "* back\n\tsub").expect("io");
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "# Day\n* a\n* back\n\tsub\n* b\n"
        );
        // Past the end clamps to the end; a missing file is created.
        let short = root.write("Calendar/20260806.md", "* one\n");
        insert_block_at_line(&short, 99, "* last").expect("io");
        assert_eq!(fs::read_to_string(&short).expect("read"), "* one\n* last\n");
        let fresh = root.0.join("Calendar/20260807.md");
        insert_block_at_line(&fresh, 0, "* only").expect("io");
        assert_eq!(fs::read_to_string(&fresh).expect("read"), "* only\n");
        // No trailing newline stays that way.
        let bare = root.write("Calendar/20260808.md", "* one");
        insert_block_at_line(&bare, 0, "* zero").expect("io");
        assert_eq!(fs::read_to_string(&bare).expect("read"), "* zero\n* one");
    }

    #[test]
    fn remove_block_lines_needs_a_unique_contiguous_match() {
        let root = ScratchRoot::new("remove-block");
        let path = root.write("Calendar/20260805.md", "* keep\n* moved\n\tsub\n* end\n");
        assert_eq!(remove_block_lines(&path, "* moved\n\tsub").expect("io"), Some(1));
        assert_eq!(fs::read_to_string(&path).expect("read"), "* keep\n* end\n");
        // Gone now: refuses rather than guessing.
        assert_eq!(remove_block_lines(&path, "* moved\n\tsub").expect("io"), None);
        // Ambiguous: two copies, nothing written.
        let twice = root.write("Calendar/20260806.md", "* x\n* y\n* x\n");
        assert_eq!(remove_block_lines(&twice, "* x").expect("io"), None);
        assert_eq!(fs::read_to_string(&twice).expect("read"), "* x\n* y\n* x\n");
        // Removing the last line of a no-trailing-newline file keeps the
        // convention.
        let bare = root.write("Calendar/20260807.md", "* a\n* b");
        assert_eq!(remove_block_lines(&bare, "* b").expect("io"), Some(1));
        assert_eq!(fs::read_to_string(&bare).expect("read"), "* a");
        for text in ["", "* moved\n", "unrelated"] {
            fs::write(&path, text).unwrap();
            assert_eq!(remove_block_lines(&path, "* moved\n\tsub").unwrap(), None);
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn block_at_top_lands_above_everything() {
        let root = ScratchRoot::new("block-top");
        let path = root.write("Calendar/20260805.md", "# Day\n* existing\n");
        insert_block_at_top(&root.0, date(2026, 8, 5), "* moved\n\tsub", "off").expect("io");
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "* moved\n\tsub\n# Day\n* existing\n"
        );
        // No trailing newline stays that way.
        let bare = root.write("Calendar/20260806.md", "* one");
        insert_block_at_top(&root.0, date(2026, 8, 6), "* zero", "off").expect("io");
        assert_eq!(fs::read_to_string(&bare).expect("read"), "* zero\n* one");
        // CRLF files keep their endings, block converted to match.
        let crlf = root.write("Calendar/20260807.md", "# Day\r\n* a\r\n");
        insert_block_at_top(&root.0, date(2026, 8, 7), "* new\n\tsub", "off").expect("io");
        assert_eq!(
            fs::read_to_string(&crlf).expect("read"),
            "* new\r\n\tsub\r\n# Day\r\n* a\r\n"
        );
    }

    #[test]
    fn block_at_top_seeds_new_days_below_the_block() {
        let root = ScratchRoot::new("block-top-seed");
        root.write("Notes/@Templates/Daily.md", "### Tasks\n\n### Notes\n");
        let future = Local::now().date_naive() + chrono::Days::new(1);
        let path =
            insert_block_at_top(&root.0, future, "* dropped", "always").expect("io");
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "* dropped\n### Tasks\n\n### Notes\n"
        );
        // A past day gets the block alone, never today's template.
        let past = date(2020, 1, 2);
        let past_path = insert_block_at_top(&root.0, past, "* old", "always").expect("io");
        assert_eq!(fs::read_to_string(&past_path).expect("read"), "* old\n");
    }

    #[test]
    fn block_under_heading_lands_at_section_end() {
        let root = ScratchRoot::new("block-heading");
        let path = root.write(
            "Calendar/20260805.md",
            "## Alpha\n* one\n#### Deep\n* deep\n\n---\n## Beta\nprose\n",
        );
        // Sub-headings don't end the section; trailing blanks and rules do.
        assert_eq!(
            insert_block_under_heading(&path, 0, "## Alpha", "* two\n\tsub").expect("io"),
            Some(4)
        );
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "## Alpha\n* one\n#### Deep\n* deep\n* two\n\tsub\n\n---\n## Beta\nprose\n"
        );
        // Last section runs to the end of the file.
        assert_eq!(
            insert_block_under_heading(&path, 8, "## Beta", "* tail").expect("io"),
            Some(10)
        );
        assert!(fs::read_to_string(&path).expect("read").ends_with("## Beta\nprose\n* tail\n"));
    }

    #[test]
    fn block_under_heading_verifies_and_relocates() {
        let root = ScratchRoot::new("block-relocate");
        let path = root.write("Notes/Plan.md", "intro\n## Tasks\n* a\n");
        // The heading moved since render: found again by content.
        assert_eq!(
            insert_block_under_heading(&path, 0, "## Tasks", "* b").expect("io"),
            Some(3)
        );
        assert_eq!(fs::read_to_string(&path).expect("read"), "intro\n## Tasks\n* a\n* b\n");
        // Gone or not a heading: nothing written.
        assert_eq!(insert_block_under_heading(&path, 1, "## Missing", "* x").expect("io"), None);
        assert_eq!(insert_block_under_heading(&path, 0, "intro", "* x").expect("io"), None);
        // Ambiguous duplicate headings at the wrong index: nothing written.
        let dup = root.write("Notes/Dup.md", "## Log\n* a\n## Log\n* b\n");
        assert_eq!(insert_block_under_heading(&dup, 1, "## Log", "* x").expect("io"), None);
        assert_eq!(fs::read_to_string(&dup).expect("read"), "## Log\n* a\n## Log\n* b\n");
        // At the right index a duplicate heading is trusted.
        assert_eq!(insert_block_under_heading(&dup, 2, "## Log", "* x").expect("io"), Some(4));
        assert_eq!(
            fs::read_to_string(&dup).expect("read"),
            "## Log\n* a\n## Log\n* b\n* x\n"
        );
        // Empty section: the block lands right under the heading.
        let empty = root.write("Notes/Empty.md", "## Open\n\n## Next\n* n\n");
        assert_eq!(insert_block_under_heading(&empty, 0, "## Open", "* first").expect("io"), Some(1));
        assert_eq!(
            fs::read_to_string(&empty).expect("read"),
            "## Open\n* first\n\n## Next\n* n\n"
        );
        // CRLF file: endings preserved, block converted.
        let crlf = root.write("Notes/Crlf.md", "## A\r\n* one\r\n## B\r\n");
        assert_eq!(insert_block_under_heading(&crlf, 0, "## A", "* two\n\tsub").expect("io"), Some(2));
        assert_eq!(
            fs::read_to_string(&crlf).expect("read"),
            "## A\r\n* one\r\n* two\r\n\tsub\r\n## B\r\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_keeps_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = ScratchRoot::new("perms");
        let path = root.write("Notes/Private.md", "* secret\n");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod");

        assert!(replace_line_on_disk(&path, 0, "* secret", "* edited").expect("io").is_some());
        let mode = fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(fs::read_to_string(&path).expect("read"), "* edited\n");
    }

    #[test]
    fn crlf_files_stay_crlf() {
        // A replacement that splits a line uses the file's own ending.
        assert_eq!(
            edit_line_in_text("* one\r\n* two\r\n", 0, "* one", |_| {
                Some("* one\n* [ ] rest".into())
            }),
            Some(("* one\r\n* [ ] rest\r\n* two\r\n".into(), 0))
        );
        // Appending matches the ending too, for separator and content.
        let root = ScratchRoot::new("crlf");
        let path = root.write("Notes/Dos.md", "* one\r\n");
        append_line(&path, "* two").expect("io");
        assert_eq!(fs::read_to_string(&path).expect("read"), "* one\r\n* two\r\n");
    }

    #[test]
    fn v9_undo_of_a_move_never_leaves_the_block_in_neither_note() {
        let root = ScratchRoot::new("move-stopped");
        let block = "* moved task\n\tsub";
        let home = root.write("Calendar/20261224.md", "a\nb\n");
        let away = root.write("Calendar/20261225.md", "* moved task\n\tsub\nc\n");
        let stopped = move_block_with_hook(&away, &home, 1, block, |step| {
            if step == 0 { Err(io::Error::other("stopped")) } else { Ok(()) }
        });
        assert!(stopped.is_err());
        let in_either =
            [&home, &away].iter().any(|p| fs::read_to_string(p).unwrap().contains(block));
        assert!(in_either, "the block is in neither note");
    }

    #[test]
    fn v9_insert_first_undo_must_check_the_target_before_it_inserts() {
        let root = ScratchRoot::new("move-edited");
        let block = "* moved task";
        let home = root.write("Calendar/20261224.md", "a\n");
        for changed in ["* moved task, edited\n", "* moved task\nx\n* moved task\n", "x\n"] {
            let away = root.write("Calendar/20261225.md", changed);
            assert_eq!(move_block_between_notes(&away, &home, 0, block).unwrap(), None);
            assert_eq!(fs::read_to_string(&home).unwrap(), "a\n");
            assert_eq!(fs::read_to_string(&away).unwrap(), changed);
        }
    }

    #[test]
    fn a_note_that_is_gone_no_longer_holds_the_block() {
        let root = ScratchRoot::new("move-gone");
        let home = root.write("Calendar/20261224.md", "a\n");
        for gone in ["Calendar/20261226.md", "Notes/No such folder/Note.md"] {
            let gone = root.0.join(gone);
            assert_eq!(move_block_between_notes(&gone, &home, 0, "* moved").unwrap(), None);
            assert_eq!(fs::read_to_string(&home).unwrap(), "a\n");
        }
    }

    #[test]
    fn a_block_moves_between_notes_and_back() {
        let root = ScratchRoot::new("move-round-trip");
        let block = "* moved\n\tsub";
        let home = root.write("Calendar/20261224.md", "a\n* moved\n\tsub\nb\n");
        let away = root.0.join("Calendar/20261225.md");
        assert_eq!(move_block_between_notes(&home, &away, 7, block).unwrap(), Some((1, 0)));
        assert_eq!(fs::read_to_string(&home).unwrap(), "a\nb\n");
        assert_eq!(fs::read_to_string(&away).unwrap(), "* moved\n\tsub\n");
        assert_eq!(move_block_between_notes(&away, &home, 1, block).unwrap(), Some((0, 1)));
        assert_eq!(fs::read_to_string(&home).unwrap(), "a\n* moved\n\tsub\nb\n");
        assert_eq!(fs::read_to_string(&away).unwrap(), "");
    }

    #[test]
    fn a_busy_note_stops_a_move_before_anything_is_written() {
        let root = ScratchRoot::new("move-busy");
        let home = root.write("Calendar/20261224.md", "a\n");
        let away = root.write("Calendar/20261225.md", "* moved\n");
        for busy in [&home, &away] {
            let lock = NoteLock::acquire(busy).unwrap();
            let error = move_block_between_notes(&away, &home, 0, "* moved").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
            drop(lock);
            assert_eq!(fs::read_to_string(&home).unwrap(), "a\n");
            assert_eq!(fs::read_to_string(&away).unwrap(), "* moved\n");
        }
    }

    #[test]
    fn a_refused_removal_takes_the_insert_back() {
        let root = ScratchRoot::new("move-refused");
        let away = root.write("Calendar/20261225.md", "* moved\nc\n");
        let fresh = root.0.join("Calendar/20261226.md");
        let home = root.write("Calendar/20261224.md", "a\n");
        for to in [&home, &fresh] {
            fs::write(&away, "* moved\nc\n").unwrap();
            // A writer that ignores the lock changes the line between the
            // two writes.
            let moved = move_block_with_hook(&away, to, 0, "* moved", |step| {
                if step == 0 { fs::write(&away, "* moved, edited\nc\n") } else { Ok(()) }
            });
            assert_eq!(moved.unwrap(), None);
            assert_eq!(fs::read_to_string(&away).unwrap(), "* moved, edited\nc\n");
        }
        assert_eq!(fs::read_to_string(&home).unwrap(), "a\n");
        assert!(!fresh.exists());
    }
}
