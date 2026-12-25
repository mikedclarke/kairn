//! The notes root on disk: layout, day and period-note discovery, the
//! Notes/ tree, conflict copies, and search across everything.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{Datelike, NaiveDate};

/// Create the root and its expected folders. Safe to call every launch:
/// existing folders (e.g. a NotePlan directory) are left untouched.
pub fn ensure_layout(root: &Path) {
    for dir in [
        root.join("Calendar"),
        root.join("Notes"),
        root.join(".kairn"),
    ] {
        if let Err(e) = fs::create_dir_all(&dir) {
            eprintln!("kairn: could not create {}: {e}", dir.display());
        }
    }
}

/// The daily note path Kairn writes to: `Calendar/YYYYMMDD.md`.
pub fn daily_path(root: &Path, date: NaiveDate) -> PathBuf {
    root.join("Calendar")
        .join(format!("{}.md", date.format("%Y%m%d")))
}

/// The daily note file that actually exists for a date, accepting NotePlan's
/// optional `.txt` extension when no `.md` file does.
pub fn daily_file(root: &Path, date: NaiveDate) -> Option<PathBuf> {
    let md = daily_path(root, date);
    if md.exists() {
        return Some(md);
    }
    let txt = md.with_extension("txt");
    txt.exists().then_some(txt)
}

/// Canonical stem of the weekly note containing `date`: `YYYY-Wnn` on ISO
/// weeks, so the year is the ISO week-year (a January date can belong to the
/// previous year's last week).
pub fn weekly_stem(date: NaiveDate) -> String {
    let iso = date.iso_week();
    format!("{}-W{:02}", iso.year(), iso.week())
}

/// Canonical stem of the monthly note containing `date`: `YYYY-MM`.
pub fn monthly_stem(date: NaiveDate) -> String {
    format!("{}-{:02}", date.year(), date.month())
}

/// The weekly note path Kairn writes to: `Calendar/YYYY-Wnn.md`.
pub fn weekly_path(root: &Path, date: NaiveDate) -> PathBuf {
    root.join("Calendar").join(format!("{}.md", weekly_stem(date)))
}

/// The monthly note path Kairn writes to: `Calendar/YYYY-MM.md`.
pub fn monthly_path(root: &Path, date: NaiveDate) -> PathBuf {
    root.join("Calendar").join(format!("{}.md", monthly_stem(date)))
}

/// The period note file that actually exists for a canonical stem, `.md`
/// preferred over NotePlan's `.txt`.
pub fn period_file(root: &Path, stem: &str) -> Option<PathBuf> {
    let md = root.join("Calendar").join(format!("{stem}.md"));
    if md.exists() {
        return Some(md);
    }
    let txt = md.with_extension("txt");
    txt.exists().then_some(txt)
}

/// One shot of the vault's file lists: a single `Calendar/` scan and one
/// `Notes/` walk, shared by everything derived from them (tasks, mentions,
/// search) instead of each doing its own walks and `exists()` probes.
pub struct VaultScan {
    /// Daily-note file per date (`.md` preferred over NotePlan's `.txt`).
    pub days: HashMap<NaiveDate, PathBuf>,
    /// Non-daily period notes with their canonical stems, newest first.
    pub periods: Vec<(String, PathBuf)>,
    /// Every note file under `Notes/` with its depth, tree order.
    pub(crate) notes: Vec<(usize, PathBuf)>,
    pub errors: Vec<ScanError>,
}

#[derive(Clone, Debug)]
pub struct ScanError {
    pub path: PathBuf,
    pub message: String,
}

impl ScanError {
    fn new(path: &Path, error: impl std::fmt::Display) -> Self {
        Self { path: path.to_path_buf(), message: error.to_string() }
    }
}

pub struct ScanReport<T> {
    pub items: Vec<T>,
    pub errors: Vec<ScanError>,
}

impl<T> ScanReport<T> {
    pub fn require_complete(self) -> Result<Vec<T>, ScanErrors> {
        if self.errors.is_empty() { Ok(self.items) } else { Err(ScanErrors(self.errors)) }
    }
}

#[derive(Debug)]
pub struct ScanErrors(pub Vec<ScanError>);

impl std::fmt::Display for ScanErrors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "incomplete vault scan")?;
        for error in &self.0 {
            write!(f, "\n{}: {}", error.path.display(), error.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for ScanErrors {}

/// A daily note read into memory, so one read serves both the task scan and
/// the mention scan. The text is shared so a cache can hand it out across
/// reloads without copying.
pub struct DayText {
    pub date: NaiveDate,
    pub path: PathBuf,
    pub text: std::sync::Arc<str>,
}

/// Note text carried across reloads, invalidated per file by modification
/// time and length: a reload stats every file but re-reads only the ones
/// that actually changed. On a real NotePlan archive that turns hundreds
/// of reads per click into a handful. One instance per file population
/// (dailies, non-daily notes) so eviction stays a simple retain.
#[derive(Default)]
pub struct TextCache {
    map: HashMap<PathBuf, (std::time::SystemTime, u64, std::sync::Arc<str>)>,
}

impl TextCache {
    /// The file's text, from cache when its mtime and length are unchanged.
    fn read(&mut self, path: &Path) -> std::io::Result<std::sync::Arc<str>> {
        let meta = fs::metadata(path)?;
        let (mtime, len) = (meta.modified()?, meta.len());
        match self.map.get(path) {
            Some((m, l, text)) if *m == mtime && *l == len => Ok(text.clone()),
            _ => {
                let text: std::sync::Arc<str> = fs::read_to_string(path)?.into();
                self.map
                    .insert(path.to_path_buf(), (mtime, len, text.clone()));
                Ok(text)
            }
        }
    }

    /// Drop entries for files no longer in the live set.
    fn retain_live(&mut self, live: &HashSet<&PathBuf>) {
        self.map.retain(|path, _| live.contains(path));
    }
}

/// A non-daily note read into memory for the task scan.
pub struct NoteText {
    pub path: PathBuf,
    pub text: std::sync::Arc<str>,
}

impl VaultScan {
    pub fn new(root: &Path) -> Self {
        let mut days: HashMap<NaiveDate, PathBuf> = HashMap::new();
        let mut periods = Vec::new();
        let mut errors = Vec::new();
        if let Err(error) = fs::metadata(root).and_then(|meta| {
            if meta.is_dir() { Ok(()) } else { Err(std::io::ErrorKind::NotADirectory.into()) }
        }) {
            errors.push(ScanError::new(root, error));
            return Self { days, periods, notes: Vec::new(), errors };
        }
        for entry in scan_entries(&root.join("Calendar"), true, &mut errors) {
            let path = entry.path();
            let ext = path.extension().and_then(|x| x.to_str());
            let is_md = matches!(ext, Some("md"));
            if !(is_md || matches!(ext, Some("txt"))) {
                continue;
            }
            match fs::metadata(&path) {
                Ok(meta) if meta.is_file() => (),
                Ok(_) => continue,
                Err(error) => { errors.push(ScanError::new(&path, error)); continue; }
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                errors.push(ScanError::new(&path, "file name is not UTF-8"));
                continue;
            };
            if stem.len() == 8
                && stem.bytes().all(|b| b.is_ascii_digit())
                && let Ok(date) = NaiveDate::parse_from_str(stem, "%Y%m%d")
            {
                match days.entry(date) {
                    std::collections::hash_map::Entry::Vacant(v) => {
                        v.insert(path);
                    }
                    std::collections::hash_map::Entry::Occupied(mut o) => {
                        if is_md {
                            o.insert(path);
                        }
                    }
                }
            } else if let Some(canon) = period_stem(stem) {
                periods.push((canon, path));
            }
        }
        periods.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let notes = scan_note_files(root, &mut errors);
        Self { days, periods, notes, errors }
    }

    /// Every note file under `Notes/`, tree order, without reading any of
    /// them: for callers that need paths (mtimes, counts), not content.
    pub fn note_files(&self) -> impl Iterator<Item = &PathBuf> {
        self.notes.iter().map(|(_, path)| path)
    }

    /// Every daily note read once, newest day first.
    pub fn read_dailies(&self) -> ScanReport<DayText> {
        self.read_dailies_cached(&mut TextCache::default())
    }

    /// [`Self::read_dailies`] through a cache that persists across reloads:
    /// unchanged files (same mtime and length) reuse their text, changed or
    /// new files are re-read, vanished files fall out of the cache.
    pub fn read_dailies_cached(&self, cache: &mut TextCache) -> ScanReport<DayText> {
        let mut errors = Vec::new();
        let mut days: Vec<(&NaiveDate, &PathBuf)> = self.days.iter().collect();
        days.sort_unstable_by(|a, b| b.0.cmp(a.0));
        let dailies: Vec<DayText> = days
            .into_iter()
            .filter_map(|(date, path)| {
                let text = cache.read(path).map_err(|error| errors.push(ScanError::new(path, error))).ok()?;
                Some(DayText { date: *date, path: path.clone(), text })
            })
            .collect();
        let live: HashSet<&PathBuf> = self.days.values().collect();
        cache.retain_live(&live);
        ScanReport { items: dailies, errors }
    }

    /// Every non-daily note (period notes and `Notes/` files) read once,
    /// through a persistent cache like [`Self::read_dailies_cached`]. Feeds
    /// the task scan; keep it on its own cache instance, not the dailies'.
    pub fn read_notes_cached(&self, cache: &mut TextCache) -> ScanReport<NoteText> {
        let mut errors = Vec::new();
        let paths = self
            .periods
            .iter()
            .map(|(_, p)| p)
            .chain(self.notes.iter().map(|(_, p)| p));
        let notes: Vec<NoteText> = paths
            .clone()
            .filter_map(|path| {
                let text = cache.read(path).map_err(|error| errors.push(ScanError::new(path, error))).ok()?;
                Some(NoteText { path: path.clone(), text })
            })
            .collect();
        let live: HashSet<&PathBuf> = paths.collect();
        cache.retain_live(&live);
        ScanReport { items: notes, errors }
    }
}

/// Every date with a daily note, from one scan of `Calendar/`.
pub fn days_with_notes(root: &Path) -> HashSet<NaiveDate> {
    VaultScan::new(root).days.into_keys().collect()
}

/// Canonical form of a `Calendar/` period-note stem that isn't a daily:
/// weekly `YYYY-Wnn`, monthly `YYYY-MM`, quarterly `YYYY-Qn`, or yearly
/// `YYYY` (`w`/`q` accepted case-insensitively). `None` for anything else.
pub fn period_stem(stem: &str) -> Option<String> {
    let (year, rest) = stem.split_at_checked(4)?;
    if !year.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if rest.is_empty() {
        return Some(year.to_string());
    }
    let rest = rest.strip_prefix('-')?;
    let upper = rest.to_ascii_uppercase();
    let ok = if let Some(week) = upper.strip_prefix('W') {
        week.len() == 2 && week.parse::<u8>().is_ok_and(|n| (1..=53).contains(&n))
    } else if let Some(quarter) = upper.strip_prefix('Q') {
        matches!(quarter, "1" | "2" | "3" | "4")
    } else {
        upper.len() == 2 && upper.parse::<u8>().is_ok_and(|n| (1..=12).contains(&n))
    };
    ok.then(|| format!("{year}-{upper}"))
}

/// Every non-daily period note in `Calendar/` with its canonical stem,
/// newest period first.
pub fn period_files(root: &Path) -> Vec<(String, PathBuf)> {
    VaultScan::new(root).periods
}

/// Syncthing conflict copies sitting next to a note: files named
/// `{stem}.sync-conflict-…` in the same folder, the pattern Syncthing uses
/// when two machines changed the file at once. These fail the daily-stem
/// rule, so without this they would be unreachable from every surface.
pub fn conflict_copies(path: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(stem)) = (
        path.parent(),
        path.file_stem().and_then(|s| s.to_str()),
    ) else {
        return Vec::new();
    };
    let prefix = format!("{stem}.sync-conflict-");
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix))
        })
        .collect();
    out.sort();
    out
}

/// The note a Syncthing conflict copy shadows: the same folder and
/// extension, with the `.sync-conflict-…` infix stripped from the name.
/// `None` when the name doesn't carry the infix.
pub fn conflict_owner(copy: &Path) -> Option<PathBuf> {
    let name = copy.file_name()?.to_str()?;
    let idx = name.find(".sync-conflict-")?;
    let ext = copy.extension()?.to_str()?;
    Some(copy.parent()?.join(format!("{}.{ext}", &name[..idx])))
}

/// Every Syncthing conflict copy in the vault with the note it shadows,
/// sorted by owner: conflicts on notes that aren't open would otherwise be
/// invisible until the note happens to be viewed.
pub fn vault_conflicts(root: &Path) -> Vec<(PathBuf, PathBuf)> {
    let is_conflict = |p: &Path| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| !n.starts_with('.') && n.contains(".sync-conflict-"))
    };
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(root.join("Calendar")) {
        for path in entries.flatten().map(|e| e.path()) {
            if path.is_file()
                && is_conflict(&path)
                && let Some(owner) = conflict_owner(&path)
            {
                out.push((owner, path));
            }
        }
    }
    for (_, path) in notes_files(root) {
        if is_conflict(&path)
            && let Some(owner) = conflict_owner(&path)
        {
            out.push((owner, path));
        }
    }
    out.sort();
    out
}

/// One visible row of the Notes browser.
#[derive(Clone, Debug, PartialEq)]
pub struct NoteEntry {
    pub path: PathBuf,
    /// Display name: folder name, or file stem without extension.
    pub name: String,
    pub is_dir: bool,
    /// NotePlan `@`-special folder (Archive, Templates, Trash…), shown last
    /// and de-emphasized.
    pub special: bool,
    pub depth: usize,
}

/// The visible rows of the `Notes/` tree given the expanded folders: folders
/// before files, alphabetical, `@`-special folders last within their level.
pub fn notes_tree(root: &Path, expanded: &HashSet<PathBuf>) -> Vec<NoteEntry> {
    let mut rows = Vec::new();
    push_tree_level(&root.join("Notes"), 0, expanded, &mut rows);
    rows
}

/// Depth backstop for the `Notes/` walks. Symlinked directories are never
/// followed (a cycle would otherwise recurse until the stack blows before
/// the window even opens), so this only guards against absurdly deep trees.
const MAX_TREE_DEPTH: usize = 24;

/// Whether a directory entry is a real directory, without following
/// symlinks: a symlinked dir is treated as an opaque file so cycles can't
/// recurse.
fn is_real_dir(entry: &fs::DirEntry) -> bool {
    entry.file_type().is_ok_and(|t| t.is_dir())
}

fn push_tree_level(
    dir: &Path,
    depth: usize,
    expanded: &HashSet<PathBuf>,
    rows: &mut Vec<NoteEntry>,
) {
    if depth > MAX_TREE_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut items: Vec<(bool, bool, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(String::from) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let is_dir = is_real_dir(&entry);
        if !is_dir {
            let ext = path.extension().and_then(|x| x.to_str());
            if !matches!(ext, Some("md") | Some("txt")) {
                continue;
            }
        }
        // Sort key: specials last, then folders before files, then name.
        items.push((name.starts_with('@'), !is_dir, name.to_lowercase(), path));
    }
    items.sort();
    for (special, not_dir, _, path) in items {
        let is_dir = !not_dir;
        let name = if is_dir {
            path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string()
        } else {
            path.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string()
        };
        rows.push(NoteEntry { path: path.clone(), name, is_dir, special, depth });
        if is_dir && expanded.contains(&path) {
            push_tree_level(&path, depth + 1, expanded, rows);
        }
    }
}

/// Every note file under `Notes/` with its folder depth, recursively,
/// deterministic order. `@Trash` is skipped everywhere links and search are
/// concerned.
pub(crate) fn notes_files(root: &Path) -> Vec<(usize, PathBuf)> {
    scan_note_files(root, &mut Vec::new())
}

fn scan_entries(dir: &Path, missing_ok: bool, errors: &mut Vec<ScanError>) -> Vec<fs::DirEntry> {
    match fs::read_dir(dir) {
        Ok(entries) => entries.filter_map(|entry| {
            entry.map_err(|error| errors.push(ScanError::new(dir, error))).ok()
        }).collect(),
        Err(error) if missing_ok && error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => { errors.push(ScanError::new(dir, error)); Vec::new() }
    }
}

fn scan_note_files(root: &Path, errors: &mut Vec<ScanError>) -> Vec<(usize, PathBuf)> {
    fn walk(dir: &Path, depth: usize, out: &mut Vec<(usize, PathBuf)>, errors: &mut Vec<ScanError>) {
        if depth > MAX_TREE_DEPTH {
            errors.push(ScanError::new(dir, "note folder exceeds the scan depth limit"));
            return;
        }
        let mut items: Vec<(PathBuf, bool)> = scan_entries(dir, depth == 0, errors)
            .into_iter().filter_map(|entry| match entry.file_type() {
                Ok(kind) => Some((entry.path(), kind.is_dir())),
                Err(error) => { errors.push(ScanError::new(&entry.path(), error)); None }
            }).collect();
        items.sort();
        for (path, is_dir) in items {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                errors.push(ScanError::new(&path, "file name is not UTF-8"));
                continue;
            };
            if name.starts_with('.') || name == "@Trash" {
                continue;
            }
            if is_dir {
                walk(&path, depth + 1, out, errors);
            } else if matches!(
                path.extension().and_then(|x| x.to_str()),
                Some("md") | Some("txt")
            ) {
                out.push((depth, path));
            }
        }
    }
    let mut out = Vec::new();
    walk(&root.join("Notes"), 0, &mut out, errors);
    out
}

/// Score `needle` against `haystack` as a case-insensitive subsequence,
/// quick-switcher style: `None` when the characters don't all appear in
/// order, otherwise higher is better. Consecutive runs and matches at word
/// starts score up; skipped characters and longer targets score down, so
/// `kprd` ranks `kairn-prd` above a scattered match.
pub fn fuzzy_score(needle: &str, haystack: &str) -> Option<i64> {
    let n: Vec<char> = needle.to_lowercase().chars().collect();
    let h: Vec<char> = haystack.to_lowercase().chars().collect();
    if n.is_empty() {
        return Some(0);
    }
    let mut score = 0i64;
    let mut hi = 0usize;
    let mut prev_match: Option<usize> = None;
    for &nc in &n {
        let start = hi;
        while hi < h.len() && h[hi] != nc {
            hi += 1;
        }
        if hi >= h.len() {
            return None;
        }
        let consecutive = prev_match.is_some_and(|p| p + 1 == hi);
        let word_start =
            hi == 0 || matches!(h[hi - 1], ' ' | '-' | '_' | '/' | '.' | '(' | '[');
        score += 4;
        if consecutive {
            score += 6;
        }
        if word_start {
            score += 8;
        }
        score -= (hi - start).min(4) as i64;
        prev_match = Some(hi);
        hi += 1;
    }
    score -= (h.len() as i64 - n.len() as i64) / 4;
    Some(score)
}

/// A day typed as a search query: `today`, `tomorrow`, `yesterday`, ISO
/// (`2026-08-12`), or a human month-day like `aug 12`, `12 Aug`, or
/// `August 12 2027`. With no year it is the nearest such day to today, among
/// last year, this year, and next year. `None` when the query isn't
/// date-shaped, names a day none of those years has, or gives a year before
/// 1900: `jan 2027` would otherwise read as 20 January in the year 27.
pub fn parse_day_query(query: &str, today: NaiveDate) -> Option<NaiveDate> {
    const FORMATS: [&str; 4] = ["%d %b %Y", "%b %d %Y", "%d %B %Y", "%B %d %Y"];
    const FIRST_YEAR: i32 = 1900;
    let month_day_year = |text: &str| {
        FORMATS.iter().find_map(|fmt| NaiveDate::parse_from_str(text, fmt).ok())
    };
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    match q.to_lowercase().as_str() {
        "today" => return Some(today),
        "tomorrow" => return today.succ_opt(),
        "yesterday" => return today.pred_opt(),
        _ => {}
    }
    if let Some(date) =
        NaiveDate::parse_from_str(q, "%Y-%m-%d").ok().or_else(|| month_day_year(q))
    {
        return (date.year() >= FIRST_YEAR).then_some(date);
    }
    // This year comes first, so it wins a tie.
    [today.year(), today.year() - 1, today.year() + 1]
        .into_iter()
        .filter_map(|year| month_day_year(&format!("{q} {year}")))
        .min_by_key(|date| (*date - today).num_days().abs())
}

/// One switcher search result.
#[derive(Clone, Debug)]
pub struct SearchHit {
    pub path: PathBuf,
    /// Set when the hit is a daily note.
    pub date: Option<NaiveDate>,
    pub name: String,
    /// The matching body line, when the match wasn't in the title.
    pub snippet: Option<String>,
}

/// What a search found: the hits that fit its limit, and how many notes
/// matched in all.
#[derive(Clone, Debug, Default)]
pub struct SearchResults {
    pub hits: Vec<SearchHit>,
    pub total: usize,
}

/// How a note matched, best first. The order is the order results are shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum MatchKind {
    /// The title holds the query as a whole word.
    TitleWord,
    /// The title holds it inside a longer word.
    TitlePart,
    /// The text holds it as a whole word.
    TextWord,
    /// The text holds it inside a longer word.
    TextPart,
    /// The title only has its letters in order.
    TitleLoose,
}

pub(crate) type Ranked = (MatchKind, i64, SearchHit);

/// How a title matches the query, and its score among titles that match the
/// same way.
pub(crate) fn rank_title(title: &str, query: &str) -> Option<(MatchKind, i64)> {
    let kind = match find_match(title, query) {
        Some(found) if found.whole_word => MatchKind::TitleWord,
        Some(_) => MatchKind::TitlePart,
        None => MatchKind::TitleLoose,
    };
    let score = fuzzy_score(query, title);
    (kind != MatchKind::TitleLoose || score.is_some()).then(|| (kind, score.unwrap_or(0)))
}

/// How a note's text matches the query, and the line to show for it: the
/// first that holds the query as a whole word, else the first that holds it.
pub(crate) fn rank_text(text: &str, query: &str) -> Option<(MatchKind, String)> {
    let mut part = None;
    for line in text.lines() {
        match find_match(line, query) {
            Some(found) if found.whole_word => {
                return Some((MatchKind::TextWord, line.trim().to_string()));
            }
            Some(_) if part.is_none() => part = Some(line),
            _ => {}
        }
    }
    part.map(|line| (MatchKind::TextPart, line.trim().to_string()))
}

/// Rank one file by its best match. `title` is how its title matches, if it
/// has one that does; `text` reads the file, and is called only when the text
/// could change the answer.
pub(crate) fn rank_file(
    hit: SearchHit,
    title: Option<(MatchKind, i64)>,
    query: &str,
    text: impl FnOnce(&Path) -> Option<String>,
) -> Option<Ranked> {
    if let Some((kind, score)) = title
        && kind < MatchKind::TextWord
    {
        return Some((kind, score, hit));
    }
    match text(&hit.path).and_then(|text| rank_text(&text, query)) {
        Some((kind, line)) => Some((kind, 0, SearchHit { snippet: Some(line), ..hit })),
        None => title.map(|(kind, score)| (kind, score, hit)),
    }
}

/// Order the matches and cut them to `limit`. Titles are best score first,
/// ties by name; text matches keep the order they came in. At least half the
/// places are kept for text matches when there are that many, or a common
/// word in titles would hide every note that is about it; a single place goes
/// to the best match.
pub(crate) fn take_ranked(mut found: Vec<Ranked>, limit: usize) -> SearchResults {
    let is_text = |kind| matches!(kind, MatchKind::TextWord | MatchKind::TextPart);
    found.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| {
            if is_text(a.0) {
                std::cmp::Ordering::Equal
            } else {
                b.1.cmp(&a.1).then_with(|| a.2.name.cmp(&b.2.name))
            }
        })
    });
    let total = found.len();
    let texts = found.iter().filter(|m| is_text(m.0)).count();
    let kept = if limit > 1 { texts.min(limit.div_ceil(2)) } else { 0 };
    let mut titles_left = limit - kept;
    let hits = found
        .into_iter()
        .filter(|(kind, ..)| {
            if *kind > MatchKind::TitlePart {
                return true;
            }
            let fits = titles_left > 0;
            titles_left = titles_left.saturating_sub(1);
            fits
        })
        .take(limit)
        .map(|(_, _, hit)| hit)
        .collect();
    SearchResults { hits, total }
}

/// Every note with a title of its own (period notes, then `Notes/` files)
/// and how that title matches, if it does.
fn titled<'a>(
    scan: &'a VaultScan,
    query: &'a str,
) -> impl Iterator<Item = (SearchHit, Option<(MatchKind, i64)>)> + 'a {
    let notes = scan
        .notes
        .iter()
        .filter_map(|(_, path)| Some((path, path.file_stem().and_then(|s| s.to_str())?)));
    let periods = scan.periods.iter().map(|(name, path)| (path, name.as_str()));
    periods.chain(notes).map(move |(path, name)| {
        let hit = SearchHit {
            path: path.clone(),
            date: None,
            name: name.to_string(),
            snippet: None,
        };
        (hit, rank_title(name, query))
    })
}

/// Search every note for `query`, ignoring case, capped at `limit`. In order:
/// titles that hold it as a whole word, titles that hold it inside a word,
/// notes whose text holds it as a whole word (dailies newest first, then
/// period notes, then notes), notes whose text holds it inside a word, and
/// titles that only have its letters in order.
pub fn search_notes(root: &Path, query: &str, limit: usize) -> Vec<SearchHit> {
    search_in(&VaultScan::new(root), query, limit)
}

/// [`search_notes`] over an existing scan, so a caller that already walked
/// the vault doesn't walk it again.
pub fn search_in(scan: &VaultScan, query: &str, limit: usize) -> Vec<SearchHit> {
    search_counted(scan, query, limit).hits
}

/// [`search_in`] that also says how many notes matched, so a caller can tell
/// when the limit cut the list.
pub fn search_counted(scan: &VaultScan, query: &str, limit: usize) -> SearchResults {
    let query = query.trim();
    if query.is_empty() {
        return SearchResults::default();
    }
    let mut days: Vec<(&NaiveDate, &PathBuf)> = scan.days.iter().collect();
    days.sort_unstable_by(|a, b| b.0.cmp(a.0));
    let dailies = days.into_iter().map(|(date, path)| {
        let hit = SearchHit {
            path: path.clone(),
            date: Some(*date),
            name: date.format("%-d %b %Y").to_string(),
            snippet: None,
        };
        (hit, None)
    });
    let found = dailies
        .chain(titled(scan, query))
        .filter_map(|(hit, title)| {
            rank_file(hit, title, query, |path| fs::read_to_string(path).ok())
        })
        .collect();
    take_ranked(found, limit)
}

/// Search note titles only, best match first: for suggesting a title when
/// one was mistyped. Daily notes have no title of their own.
pub fn search_titles(root: &Path, query: &str, limit: usize) -> Vec<SearchHit> {
    let query = query.trim();
    if query.is_empty() {
        return Vec::new();
    }
    let found = titled(&VaultScan::new(root), query)
        .filter_map(|(hit, title)| title.map(|(kind, score)| (kind, score, hit)))
        .collect();
    take_ranked(found, limit).hits
}

/// Where a query sits in a text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextMatch {
    /// Byte range in the text searched.
    pub range: std::ops::Range<usize>,
    /// Whether the match is a whole word there, not part of a longer one.
    pub whole_word: bool,
}

/// Find `query` in `text`, ignoring case: the first place it stands as a
/// whole word, else the first place it appears at all.
pub fn find_match(text: &str, query: &str) -> Option<TextMatch> {
    let (first, last) = (query.chars().next()?, query.chars().next_back()?);
    let mut part = None;
    let mut check = |start: usize, end: usize| {
        // An edge is inside a word only when there are letters or digits on
        // both sides of it.
        let joined = |inside: char, outside: Option<char>| {
            inside.is_alphanumeric() && outside.is_some_and(char::is_alphanumeric)
        };
        let whole_word = !joined(first, text[..start].chars().next_back())
            && !joined(last, text[end..].chars().next());
        let found = TextMatch { range: start..end, whole_word };
        if whole_word {
            return Some(found);
        }
        part.get_or_insert(found);
        None
    };
    // ASCII is compared in place: this runs over every line of every note.
    let whole = if query.is_ascii() {
        let n = query.as_bytes();
        text.as_bytes()
            .windows(n.len())
            .enumerate()
            .filter(|(_, w)| w.eq_ignore_ascii_case(n))
            .find_map(|(start, _)| check(start, start + n.len()))
    } else {
        let needle: Vec<char> = query.chars().flat_map(fold_case).collect();
        text.char_indices().find_map(|(start, _)| {
            let len = folded_prefix_len(&text[start..], &needle)?;
            check(start, start + len)
        })
    };
    whole.or(part)
}

/// Lower case for matching. The two lower-case forms of sigma count as one:
/// which is written depends on where in the word it falls.
fn fold_case(c: char) -> impl Iterator<Item = char> {
    c.to_lowercase().map(|c| if c == 'ς' { 'σ' } else { c })
}

/// The length in bytes of the start of `text` that folds to `needle`.
fn folded_prefix_len(text: &str, needle: &[char]) -> Option<usize> {
    let mut left = needle.iter();
    for (at, c) in text.char_indices() {
        if left.as_slice().is_empty() {
            return Some(at);
        }
        for folded in fold_case(c) {
            if left.next().is_some_and(|n| *n != folded) {
                return None;
            }
        }
    }
    left.as_slice().is_empty().then_some(text.len())
}

/// Case-insensitive substring test against an already-lowercased needle,
/// without allocating a lowercased copy of every line: ASCII needles use a
/// windowed byte comparison, anything else falls back to `to_lowercase`.
pub(crate) fn contains_insensitive(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if needle_lower.is_ascii() {
        let n = needle_lower.as_bytes();
        haystack
            .as_bytes()
            .windows(n.len())
            .any(|w| w.eq_ignore_ascii_case(n))
    } else {
        haystack.to_lowercase().contains(needle_lower)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ScratchRoot;

    #[test]
    fn daily_cache_reuses_invalidates_and_evicts() {
        let root = ScratchRoot::new("dailycache");
        let a = root.write("Calendar/20260805.md", "* task a\n");
        let b = root.write("Calendar/20260806.md", "* task b\n");

        let mut cache = TextCache::default();
        let dailies = VaultScan::new(&root.0).read_dailies_cached(&mut cache).require_complete().unwrap();
        assert_eq!(dailies.len(), 2);
        assert_eq!(cache.map.len(), 2);
        let first_arc = cache.map[&a].2.clone();

        // Unchanged files hand back the same shared text, no fresh read.
        let dailies = VaultScan::new(&root.0).read_dailies_cached(&mut cache).require_complete().unwrap();
        assert!(std::sync::Arc::ptr_eq(
            &dailies.iter().find(|d| d.path == a).expect("day a").text,
            &first_arc
        ));

        // A changed file re-reads (length change invalidates regardless of
        // mtime resolution).
        std::fs::write(&b, "* task b\n* task b2\n").expect("rewrite");
        let dailies = VaultScan::new(&root.0).read_dailies_cached(&mut cache).require_complete().unwrap();
        let day_b = dailies.iter().find(|d| d.path == b).expect("day b");
        assert!(day_b.text.contains("b2"));

        // A vanished file falls out of the cache.
        std::fs::remove_file(&b).expect("remove");
        let dailies = VaultScan::new(&root.0).read_dailies_cached(&mut cache).require_complete().unwrap();
        assert_eq!(dailies.len(), 1);
        assert_eq!(cache.map.len(), 1);
        assert!(cache.map.contains_key(&a));
    }

    #[test]
    fn a_file_removed_after_discovery_is_a_read_error() {
        let root = ScratchRoot::new("scan-removed");
        let path = root.write("Calendar/20260805.md", "* task\n");
        let scan = VaultScan::new(&root.0);
        fs::remove_file(&path).unwrap();
        let result = scan.read_dailies();
        assert!(result.items.is_empty());
        assert_eq!(result.errors.len(), 1);
        assert_eq!(result.errors[0].path, path);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_calendar_is_a_discovery_error() {
        use std::os::unix::fs::PermissionsExt;
        let root = ScratchRoot::new("scan-permissions");
        let calendar = root.0.join("Calendar");
        let permissions = fs::metadata(&calendar).unwrap().permissions();
        fs::set_permissions(&calendar, fs::Permissions::from_mode(0o000)).unwrap();
        let can_read = fs::read_dir(&calendar).is_ok();
        let scan = VaultScan::new(&root.0);
        fs::set_permissions(&calendar, permissions).unwrap();
        if !can_read {
            assert_eq!(scan.errors.len(), 1);
            assert_eq!(scan.errors[0].path, calendar);
        }
    }

    #[test]
    fn day_filenames() {
        let d = NaiveDate::from_ymd_opt(2026, 8, 6).expect("valid date");
        assert!(daily_path(Path::new("/root"), d).ends_with("Calendar/20260806.md"));
    }

    #[test]
    fn weekly_and_monthly_stems_and_paths() {
        let d = NaiveDate::from_ymd_opt(2026, 8, 14).expect("valid");
        assert_eq!(weekly_stem(d), "2026-W33");
        assert_eq!(monthly_stem(d), "2026-08");
        assert!(weekly_path(Path::new("/root"), d).ends_with("Calendar/2026-W33.md"));
        assert!(monthly_path(Path::new("/root"), d).ends_with("Calendar/2026-08.md"));
        // ISO week-year: 2027-01-01 falls in 2026's last ISO week.
        let jan = NaiveDate::from_ymd_opt(2027, 1, 1).expect("valid");
        assert_eq!(weekly_stem(jan), "2026-W53");
        assert_eq!(monthly_stem(jan), "2027-01");
        // The stems round-trip through the scanner's canonicaliser.
        assert_eq!(period_stem(&weekly_stem(d)).as_deref(), Some("2026-W33"));
        assert_eq!(period_stem(&monthly_stem(d)).as_deref(), Some("2026-08"));
    }

    #[test]
    fn period_file_prefers_md_over_txt() {
        let root = ScratchRoot::new("periodfile");
        assert_eq!(period_file(&root.0, "2026-W33"), None);
        let txt = root.write("Calendar/2026-W33.txt", "* weekly\n");
        assert_eq!(period_file(&root.0, "2026-W33"), Some(txt));
        let md = root.write("Calendar/2026-W33.md", "* weekly\n");
        assert_eq!(period_file(&root.0, "2026-W33"), Some(md));
    }

    #[test]
    fn period_stems() {
        assert_eq!(period_stem("2026-W32").as_deref(), Some("2026-W32"));
        assert_eq!(period_stem("2026-w32").as_deref(), Some("2026-W32"));
        assert_eq!(period_stem("2026-08").as_deref(), Some("2026-08"));
        assert_eq!(period_stem("2026-Q3").as_deref(), Some("2026-Q3"));
        assert_eq!(period_stem("2026").as_deref(), Some("2026"));
        for bad in ["20260807", "2026-W54", "2026-W1", "2026-13", "2026-Q5", "2026-", "plan", "202"] {
            assert_eq!(period_stem(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn day_scan_ignores_directories() {
        let root = ScratchRoot::new("daydirs");
        std::fs::create_dir_all(root.0.join("Calendar/20260805.md")).expect("mkdir");
        root.write("Calendar/20260806.md", "* real\n");
        let days = days_with_notes(&root.0);
        assert_eq!(days.len(), 1);
        assert!(days.contains(&NaiveDate::from_ymd_opt(2026, 8, 6).expect("valid")));
    }

    #[test]
    fn conflict_copies_are_found() {
        let root = ScratchRoot::new("conflict");
        let day = root.write("Calendar/20260806.md", "* mine\n");
        let copy = root.write(
            "Calendar/20260806.sync-conflict-20260807-101112-AAAAAAA.md",
            "* theirs\n",
        );
        root.write("Calendar/20260807.md", "* unrelated\n");

        assert_eq!(conflict_copies(&day), vec![copy.clone()]);
        // The copy itself has no copies, and unrelated days are untouched.
        assert!(conflict_copies(&copy).is_empty());
        assert!(conflict_copies(&root.0.join("Calendar/20260807.md")).is_empty());
    }

    #[test]
    fn conflict_owner_strips_the_infix() {
        let copy = Path::new("/v/Calendar/20260811.sync-conflict-20260812-084345-IPHONE.md");
        assert_eq!(
            conflict_owner(copy),
            Some(PathBuf::from("/v/Calendar/20260811.md"))
        );
        assert_eq!(conflict_owner(Path::new("/v/Calendar/20260811.md")), None);
    }

    #[test]
    fn vault_conflicts_cover_calendar_and_notes() {
        let root = ScratchRoot::new("vault-conflicts");
        let day = root.write("Calendar/20260806.md", "* mine\n");
        let day_copy = root.write(
            "Calendar/20260806.sync-conflict-20260807-101112-AAAAAAA.md",
            "* theirs\n",
        );
        let note = root.write("Notes/Projects/Plan.md", "# plan\n");
        let note_copy = root.write(
            "Notes/Projects/Plan.sync-conflict-20260808-090000-BBBBBBB.md",
            "# stale plan\n",
        );
        let _day_lock = crate::NoteLock::acquire(&day_copy).unwrap();
        let _note_lock = crate::NoteLock::acquire(&note_copy).unwrap();
        root.write("Calendar/.20260806.sync-conflict-LOCAL.md.kairn-tmp.pending", "partial");
        root.write("Calendar/20260807.md", "* unrelated\n");

        assert_eq!(
            vault_conflicts(&root.0),
            vec![(day, day_copy), (note, note_copy)]
        );
    }

    #[test]
    fn day_queries_parse() {
        let today = NaiveDate::from_ymd_opt(2026, 8, 7).expect("valid");
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).expect("valid");
        assert_eq!(parse_day_query("2026-08-12", today), Some(d(2026, 8, 12)));
        assert_eq!(parse_day_query("aug 12", today), Some(d(2026, 8, 12)));
        assert_eq!(parse_day_query("12 Aug", today), Some(d(2026, 8, 12)));
        assert_eq!(parse_day_query("August 12 2027", today), Some(d(2027, 8, 12)));
        assert_eq!(parse_day_query("today", today), Some(d(2026, 8, 7)));
        assert_eq!(parse_day_query("Tomorrow", today), Some(d(2026, 8, 8)));
        assert_eq!(parse_day_query(" yesterday ", today), Some(d(2026, 8, 6)));
        assert_eq!(parse_day_query("kairn", today), None);
        assert_eq!(parse_day_query("", today), None);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_cycles_do_not_recurse() {
        let root = ScratchRoot::new("symlink");
        root.write("Notes/deep/Real.md", "# real\n");
        // A cycle: Notes/deep/loop -> Notes. Following it would recurse
        // until the stack blew, before the window even opened.
        std::os::unix::fs::symlink(root.0.join("Notes"), root.0.join("Notes/deep/loop"))
            .expect("symlink");

        let expanded: HashSet<PathBuf> =
            [root.0.join("Notes/deep"), root.0.join("Notes/deep/loop")].into();
        // Both walks terminate; the symlinked dir is not descended into.
        let rows = notes_tree(&root.0, &expanded);
        assert!(rows.iter().any(|r| r.name == "Real"));
        let hits = search_notes(&root.0, "real", 10);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn fuzzy_scoring() {
        // In-order subsequences match, missing or out-of-order chars don't.
        assert!(fuzzy_score("kprd", "kairn-prd").is_some());
        assert_eq!(fuzzy_score("kprdx", "kairn-prd"), None);
        assert_eq!(fuzzy_score("drp", "kairn-prd"), None);
        // Case-insensitive.
        assert!(fuzzy_score("ALPHA", "Alpha project").is_some());
        // A consecutive run outranks the same chars scattered mid-word.
        let tight = fuzzy_score("plan", "planning").expect("matches");
        let scattered = fuzzy_score("plan", "pxlxaxnx").expect("matches");
        assert!(tight > scattered);
        // Word-start matches outrank mid-word ones.
        let word_start = fuzzy_score("kp", "kairn prd").expect("matches");
        let mid_word = fuzzy_score("kp", "akkkp").expect("matches");
        assert!(word_start > mid_word);
    }

    #[test]
    fn search_ranks_fuzzy_titles() {
        let root = ScratchRoot::new("fuzzy");
        root.write("Notes/kairn-prd.md", "spec\n");
        root.write("Notes/kitchen plans and records.md", "stuff\n");

        // Both titles contain k,p,r,d in order; the tight match ranks first.
        let hits = search_notes(&root.0, "kprd", 10);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].name, "kairn-prd");
        assert_eq!(hits[1].name, "kitchen plans and records");
    }

    #[test]
    fn search_titles_then_content() {
        let root = ScratchRoot::new("search");
        root.write("Notes/Alpha project.md", "body without the word\n");
        root.write("Notes/Beta.md", "mentions alpha inline\n");
        root.write("Calendar/20260805.md", "* alpha task\n");

        let hits = search_notes(&root.0, "ALPHA", 10);
        assert_eq!(hits.len(), 3);
        // Title match first, no snippet.
        assert_eq!(hits[0].name, "Alpha project");
        assert_eq!(hits[0].snippet, None);
        // Then body matches: the daily before the note, snippets trimmed.
        assert_eq!(hits[1].date, NaiveDate::from_ymd_opt(2026, 8, 5));
        assert_eq!(hits[1].snippet.as_deref(), Some("* alpha task"));
        assert_eq!(hits[2].name, "Beta");

        assert_eq!(search_notes(&root.0, "  ", 10).len(), 0);
        assert_eq!(search_notes(&root.0, "alpha", 1).len(), 1);
    }

    #[test]
    fn f5_search_skips_bodies() {
        let root = ScratchRoot::new("search-bodies");
        // Titles that hold s, e and o in order but not the word.
        for i in 0..12 {
            root.write(&format!("Notes/Site review notes {i}.md"), "nothing here\n");
        }
        root.write("Calendar/20261224.md", "* seo report\n");
        root.write("Notes/Budget.md", "the seo budget\n");
        let hits = search_notes(&root.0, "seo", 12);
        assert!(hits.iter().any(|h| h.snippet.is_some()), "{hits:?}");
    }

    #[test]
    fn f1_body_matches_are_not_crowded_out_by_scattered_titles() {
        let root = ScratchRoot::new("search-crowded");
        for i in 0..25 {
            root.write(&format!("Notes/Invoice batch {i:02}.md"), "nothing\n");
        }
        root.write("Notes/Money.md", "the VAT return\n");
        let hits = search_notes(&root.0, "vat", 20);
        let money = hits.iter().find(|h| h.name == "Money");
        assert_eq!(money.and_then(|h| h.snippet.as_deref()), Some("the VAT return"), "{hits:?}");
    }

    #[test]
    fn a_whole_word_in_the_text_ranks_above_part_words() {
        let root = ScratchRoot::new("search-whole-word");
        for i in 0..25 {
            root.write(&format!("Notes/Aa {i:02}.md"), "something similar\n");
        }
        root.write("Notes/Zz.md", "a similar line\nthe sim test\n");
        let hits = search_notes(&root.0, "sim", 20);
        assert_eq!(hits.len(), 20);
        assert_eq!(hits[0].name, "Zz");
        // The line shown is the one that holds the word itself.
        assert_eq!(hits[0].snippet.as_deref(), Some("the sim test"));
    }

    #[test]
    fn title_matches_leave_half_the_places_to_text_matches() {
        let root = ScratchRoot::new("search-half");
        for i in 0..30 {
            root.write(&format!("Notes/Acme {i:02}.md"), "nothing\n");
            root.write(&format!("Notes/Call {i:02}.md"), "rang acme\n");
        }
        let texts = |limit| {
            let hits = search_notes(&root.0, "acme", limit);
            assert_eq!(hits.len(), limit);
            hits.iter().filter(|h| h.snippet.is_some()).count()
        };
        assert_eq!(texts(20), 10);
        assert_eq!(texts(5), 3);
    }

    #[test]
    fn search_orders_the_five_kinds_of_match() {
        let root = ScratchRoot::new("search-order");
        root.write("Notes/Salt import map.md", "nothing\n");
        root.write("Notes/Beta.md", "a simple line\n");
        root.write("Notes/Gamma.md", "the sim card\n");
        root.write("Notes/Similar work.md", "nothing\n");
        root.write("Notes/New sim.md", "nothing\n");
        // Loose in the title and a whole word in the text: the text counts.
        root.write("Notes/Slim fit.md", "sim again\n");
        let hits = search_notes(&root.0, "sim", 10);
        let names: Vec<&str> = hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["New sim", "Similar work", "Gamma", "Slim fit", "Beta", "Salt import map"]);
        assert_eq!(hits[3].snippet.as_deref(), Some("sim again"));
    }

    #[test]
    fn f7_dates() {
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).expect("valid");
        let christmas_eve = d(2026, 12, 24);
        for q in ["jan 5", "5 jan", "january 5", "Jan 5 2027", "2027-01-05"] {
            assert_eq!(parse_day_query(q, christmas_eve), Some(d(2027, 1, 5)), "{q:?}");
        }
        assert_eq!(parse_day_query("dec 28", d(2027, 1, 3)), Some(d(2026, 12, 28)));
        for q in ["jan 2027", "dec 2026", "0027-01-05", "5 jan 27", "jan 5 1899"] {
            assert_eq!(parse_day_query(q, christmas_eve), None, "{q:?}");
        }
        assert_eq!(parse_day_query("jan 5 1900", christmas_eve), Some(d(1900, 1, 5)));
        // Only years that have the day are looked at.
        assert_eq!(parse_day_query("feb 29", d(2026, 6, 1)), None);
        assert_eq!(parse_day_query("feb 29", d(2027, 6, 1)), Some(d(2028, 2, 29)));
    }

    #[test]
    fn a_cut_search_still_counts_every_match() {
        let root = ScratchRoot::new("search-total");
        for i in 0..15 {
            root.write(&format!("Notes/Acme {i:02}.md"), "acme again\n");
            root.write(&format!("Notes/Call {i:02}.md"), "rang acme\n");
        }
        root.write("Notes/Active members.md", "nothing\n");
        root.write("Notes/Other.md", "nothing\n");
        let scan = VaultScan::new(&root.0);
        let found = search_counted(&scan, "acme", 20);
        assert_eq!((found.hits.len(), found.total), (20, 31));
        // Room for all: each note once, by its best match.
        let found = search_counted(&scan, "acme", 100);
        assert_eq!((found.hits.len(), found.total), (31, 31));
        assert_eq!(found.hits.last().map(|h| h.name.as_str()), Some("Active members"));
        assert_eq!(search_counted(&scan, "acme", 0).total, 31);
        assert_eq!(search_counted(&scan, " ", 20).total, 0);
    }

    #[test]
    fn a_single_place_goes_to_the_best_match() {
        let root = ScratchRoot::new("search-one");
        root.write("Notes/Alpha.md", "nothing\n");
        root.write("Notes/Beta.md", "see alpha\n");
        assert_eq!(search_notes(&root.0, "alpha", 1)[0].name, "Alpha");
    }

    #[test]
    fn a_title_search_never_looks_at_the_text() {
        let root = ScratchRoot::new("search-titles");
        root.write("Notes/Kairn plan.md", "nothing\n");
        root.write("Notes/Planning.md", "nothing\n");
        root.write("Notes/Paul and Anna.md", "nothing\n");
        root.write("Notes/Money.md", "the plan\n");
        root.write("Calendar/20260805.md", "* plan\n");
        let names = |limit| -> Vec<String> {
            search_titles(&root.0, "plan", limit).into_iter().map(|h| h.name).collect()
        };
        assert_eq!(names(4), ["Kairn plan", "Planning", "Paul and Anna"]);
        assert_eq!(names(1), ["Kairn plan"]);
        assert!(search_titles(&root.0, " ", 4).is_empty());
    }

    #[test]
    fn a_match_is_found_by_whole_word_first() {
        let at = |text: &str, query: &str| {
            find_match(text, query).map(|m| (text[m.range].to_string(), m.whole_word))
        };
        assert_eq!(at("a similar SIM card", "sim"), Some(("SIM".into(), true)));
        assert_eq!(at("a similar card", "sim"), Some(("sim".into(), false)));
        assert_eq!(at("sim_test", "sim"), Some(("sim".into(), true)));
        // A query that starts or ends with a mark brings its own edge.
        assert_eq!(at("C++17", "c++"), Some(("C++".into(), true)));
        assert_eq!(at("Le CAFÉ noir", "café"), Some(("CAFÉ".into(), true)));
        assert_eq!(at("ΟΔΟΣ", "οδος"), Some(("ΟΔΟΣ".into(), true)));
        // A letter that is longer in lower case keeps the place right.
        assert_eq!(at("İİ été", "été"), Some(("été".into(), true)));
        assert_eq!(at("abc", "x"), None);
        assert_eq!(at("abc", ""), None);
    }
}
