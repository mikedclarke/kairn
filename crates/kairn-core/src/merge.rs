//! Line-based three-way merge: how buffered edits and disk changes combine
//! without either side being clobbered. Deliberately line-granular: a
//! same-line collision is surfaced as a conflict rather than character-merged,
//! because an honest banner beats a silently wrong splice. Changes to
//! neighbouring lines are not a collision.

use std::collections::HashMap;
use std::ops::Range;

/// The outcome of a three-way merge. `conflicts` holds the local side of any
/// hunk that collided with a disk change (the disk side is already in
/// `text`); callers surface these so nothing typed is silently dropped.
pub struct Merged {
    pub text: String,
    pub conflicts: Vec<String>,
}

/// Merge two descendants of `base`: `disk` (what the file holds now) and
/// `ours` (the edited buffer). Changes that share no base line combine, in
/// base order, even on neighbouring lines: an insertion at the edge of the
/// other side's change stands beside it, and a removal next to an insertion is
/// honoured. Where both sides changed the same base lines differently, the
/// disk side wins and our side is returned as a conflict. Line endings are the
/// caller's problem: this operates on `\n` only.
pub fn merge3(base: &str, disk: &str, ours: &str) -> Merged {
    merge_with(base, disk, ours, false)
}

/// [`merge3`], except where both sides inserted lines at the same point: there
/// the result is disk's inserted lines followed by ours', leaving out the run
/// our lines open with when disk's lines open or end with the same run, and
/// keeping our blank lines only between our kept non-blank lines. A line of
/// ours that disk holds elsewhere, or under another heading, stays, and a code
/// block is left out whole or not at all. Two insertions are never a conflict.
/// Everything else resolves exactly as in [`merge3`].
///
/// This is for paths where both sides adding lines is the normal case (two
/// devices writing into one daily note), not for the desktop editor's saves.
pub fn merge3_keep_both(base: &str, disk: &str, ours: &str) -> Merged {
    merge_with(base, disk, ours, true)
}

fn merge_with(base: &str, disk: &str, ours: &str, keep_both: bool) -> Merged {
    if disk == base || disk == ours {
        return Merged { text: ours.to_string(), conflicts: Vec::new() };
    }
    if ours == base {
        return Merged { text: disk.to_string(), conflicts: Vec::new() };
    }

    // A terminal newline is not a blank line competing with an EOF insertion.
    let b: Vec<&str> = base.split_terminator('\n').collect();
    let d: Vec<&str> = disk.split_terminator('\n').collect();
    let o: Vec<&str> = ours.split_terminator('\n').collect();

    let mut to_disk: Vec<Option<usize>> = vec![None; b.len()];
    for (i, j) in lcs_pairs(&b, &d) {
        to_disk[i] = Some(j);
    }
    let mut to_ours: Vec<Option<usize>> = vec![None; b.len()];
    for (i, k) in lcs_pairs(&b, &o) {
        to_ours[i] = Some(k);
    }

    let mut out: Vec<&str> = Vec::new();
    let mut conflicts: Vec<String> = Vec::new();
    let (mut bi, mut dj, mut ok) = (0usize, 0usize, 0usize);

    // Anchors are base lines still present on both sides. Each side's LCS is
    // monotone, so walking anchors in base order keeps all three pointers
    // advancing; the regions between anchors are the hunks to resolve.
    let anchors: Vec<(usize, usize, usize)> = (0..b.len())
        .filter_map(|i| Some((i, to_disk[i]?, to_ours[i]?)))
        .collect();

    let end = (b.len(), d.len(), o.len());
    for (ai, aj, ak) in anchors.into_iter().chain(std::iter::once(end)) {
        let disk = Side::new(&d[dj..aj], &to_disk[bi..ai], dj);
        let ours = Side::new(&o[ok..ak], &to_ours[bi..ai], ok);
        resolve_region(&b[bi..ai], &disk, &ours, keep_both, &mut out, &mut conflicts);
        out.extend(b.get(ai));
        (bi, dj, ok) = (ai + 1, aj + 1, ak + 1);
    }

    let trailing_newline = if ours.ends_with('\n') == base.ends_with('\n') {
        disk.ends_with('\n')
    } else {
        ours.ends_with('\n')
    };
    let mut text = out.join("\n");
    if !out.is_empty() && trailing_newline {
        text.push('\n');
    }
    Merged { text, conflicts }
}

/// Base lines `base` became the side's lines `lines`. An insertion has an
/// empty `base`, a removal empty `lines`.
struct Hunk {
    base: Range<usize>,
    lines: Range<usize>,
}

/// One side of a region between anchors: its lines, and its changes there.
struct Side<'t, 'a> {
    lines: &'t [&'a str],
    hunks: Vec<Hunk>,
}

impl<'t, 'a> Side<'t, 'a> {
    /// `partners` holds, for each base line of the region, the line it matches
    /// on this side, counted from `offset` lines before the region.
    fn new(lines: &'t [&'a str], partners: &[Option<usize>], offset: usize) -> Self {
        let mut hunks = Vec::new();
        let (mut i, mut j) = (0, 0);
        let matched = partners.iter().enumerate().filter_map(|(i, p)| Some((i, (*p)? - offset)));
        for (mi, mj) in matched.chain(std::iter::once((partners.len(), lines.len()))) {
            if mi > i || mj > j {
                hunks.push(Hunk { base: i..mi, lines: j..mj });
            }
            (i, j) = (mi + 1, mj + 1);
        }
        Self { lines, hunks }
    }

    /// What the base lines `range` read as on this side, given its `hunks` there.
    fn read(&self, base: &[&'a str], hunks: &[Hunk], range: Range<usize>) -> Vec<&'a str> {
        let mut out = Vec::new();
        let mut at = range.start;
        for h in hunks {
            out.extend_from_slice(&base[at..h.base.start]);
            out.extend_from_slice(&self.lines[h.lines.clone()]);
            at = h.base.end;
        }
        out.extend_from_slice(&base[at..range.end]);
        out
    }
}

/// Resolve a region between anchors into the output, taking apart the changes
/// that share no base line.
///
/// Where a line is repeated, which copy a side removed cannot be told, and the
/// two comparisons may name different copies for the same removal. If taking
/// the changes apart would lose a line both sides still hold, the region is
/// one collision instead.
fn resolve_region<'a>(
    base: &[&'a str],
    disk: &Side<'_, 'a>,
    ours: &Side<'_, 'a>,
    keep_both: bool,
    out: &mut Vec<&'a str>,
    conflicts: &mut Vec<String>,
) {
    if disk.lines == ours.lines {
        out.extend_from_slice(ours.lines);
        return;
    }
    let mut merged = Vec::new();
    let mut reported = Vec::new();
    split_region(base, disk, ours, keep_both, &mut merged, &mut reported);

    let kept = line_counts(merged.iter().copied().chain(reported.iter().flat_map(|c| c.split('\n'))));
    let on_disk = line_counts(disk.lines.iter().copied());
    let in_ours = line_counts(ours.lines.iter().copied());
    let count = |of: &HashMap<&str, usize>, line: &str| of.get(line).copied().unwrap_or(0);
    let lost = |l: &str| count(&kept, l) < count(&on_disk, l).min(count(&in_ours, l));
    if base.iter().any(|l| !is_blank(l) && lost(l)) {
        resolve(base, disk.lines, ours.lines, keep_both, out, conflicts);
    } else {
        out.append(&mut merged);
        conflicts.append(&mut reported);
    }
}

fn line_counts<'l>(lines: impl Iterator<Item = &'l str>) -> HashMap<&'l str, usize> {
    let mut counts = HashMap::new();
    for line in lines {
        *counts.entry(line).or_default() += 1;
    }
    counts
}

/// Resolve each group of changes that meet, and each change that meets none,
/// on its own.
fn split_region<'a>(
    base: &[&'a str],
    disk: &Side<'_, 'a>,
    ours: &Side<'_, 'a>,
    keep_both: bool,
    out: &mut Vec<&'a str>,
    conflicts: &mut Vec<String>,
) {
    let (mut at, mut di, mut oi) = (0, 0, 0);
    loop {
        // An insertion comes before a change that starts at the same line.
        let next = [disk.hunks.get(di), ours.hunks.get(oi)];
        let Some((start, mut end)) =
            next.into_iter().flatten().map(|h| (h.base.start, h.base.end)).min()
        else {
            break;
        };
        // Changes meet when they share a base line, or insert at one point.
        let meets = |h: &&Hunk, end: usize| h.base.start < end || h.base == (start..end);
        let (d0, o0) = (di, oi);
        loop {
            if let Some(h) = disk.hunks.get(di).filter(|h| meets(h, end)) {
                end = end.max(h.base.end);
                di += 1;
            } else if let Some(h) = ours.hunks.get(oi).filter(|h| meets(h, end)) {
                end = end.max(h.base.end);
                oi += 1;
            } else {
                break;
            }
        }
        out.extend_from_slice(&base[at..start]);
        let disk_lines = disk.read(base, &disk.hunks[d0..di], start..end);
        let our_lines = ours.read(base, &ours.hunks[o0..oi], start..end);
        resolve(&base[start..end], &disk_lines, &our_lines, keep_both, out, conflicts);
        at = end;
    }
    out.extend_from_slice(&base[at..]);
}

/// Resolve changes that meet, or one side's change alone, into the output.
fn resolve<'a>(
    base: &[&'a str],
    disk: &[&'a str],
    ours: &[&'a str],
    keep_both: bool,
    out: &mut Vec<&'a str>,
    conflicts: &mut Vec<String>,
) {
    if disk == base || disk == ours {
        out.extend_from_slice(ours);
    } else if ours == base {
        out.extend_from_slice(disk);
    } else if base.is_empty() && keep_both {
        out.extend_from_slice(disk);
        // Our blank lines survive only as spacing between lines we keep.
        let typed: Vec<usize> = (0..ours.len()).filter(|i| !is_blank(ours[*i])).collect();
        let kept = &typed[repeated_run(disk, ours)..];
        if let (Some(first), Some(last)) = (kept.first(), kept.last()) {
            out.extend_from_slice(&ours[*first..=*last]);
        }
    } else if base.is_empty() {
        out.extend_from_slice(disk);
        out.extend_from_slice(ours);
    } else {
        out.extend_from_slice(disk);
        // Our side of the collision is preserved for the caller; a hunk of
        // nothing but empty lines carries no typed content worth surfacing.
        if ours.iter().any(|l| !l.is_empty()) {
            conflicts.push(ours.join("\n"));
        }
    }
}

/// How many of our leading non-blank lines repeat what disk inserted at the
/// same point: the longest run that both sides open with, or that disk's lines
/// end with and ours open with. Blank lines are not compared.
fn repeated_run(disk: &[&str], ours: &[&str]) -> usize {
    let disk: Vec<&str> = disk.iter().copied().filter(|l| !is_blank(l)).collect();
    let ours: Vec<&str> = ours.iter().copied().filter(|l| !is_blank(l)).collect();
    (1..=disk.len().min(ours.len()))
        .rev()
        .find(|&n| {
            let run = &ours[..n];
            let (before, tail) = disk.split_at(disk.len() - n);
            // Lines disk put under a heading of its own are not the ones we
            // put under the heading above, unless the run brings its heading.
            let same_heading = is_heading(run[0]) || !before.iter().any(|l| is_heading(l));
            (disk.starts_with(run) || (tail == run && same_heading)) && fences_are_paired(run)
        })
        .unwrap_or(0)
}

/// Whether every code block that opens in `lines` also closes there.
fn fences_are_paired(lines: &[&str]) -> bool {
    let mut open = None;
    for line in lines {
        let line = line.trim();
        let Some(mark) = ["```", "~~~"].into_iter().find(|m| line.starts_with(m)) else {
            continue;
        };
        match open {
            None => open = Some(mark),
            // A closing fence is the marks alone.
            Some(m) if m == mark && line.trim_start_matches(&mark[..1]).is_empty() => open = None,
            Some(_) => {}
        }
    }
    open.is_none()
}

fn is_blank(line: &str) -> bool {
    line.trim().is_empty()
}

/// Slot the lines a user typed over a placeholder note into the real note that
/// has since arrived, instead of merging two unrelated versions of the file.
///
/// `seed` is the placeholder the editor showed (a blank day's template),
/// `edited` what the user turned it into, and `disk` the real note. The user's
/// lines are those a line diff from `seed` to `edited` shows as inserted, plus
/// the new form of any seed line they changed; seed lines they deleted are
/// ignored. Each run of those lines goes to the end of the section on `disk`
/// whose heading matches the nearest seed heading above it in `edited` (after
/// trimming and dropping `==` highlight marks): after the section's last
/// non-blank line, before the next heading of any level. Lines with no such
/// heading, or whose heading `disk` lacks, are appended after one blank line.
/// `disk`'s line endings and trailing newline are kept. An untouched or empty
/// `edited` returns `disk` as it is.
pub fn adopt_seeded(seed: &str, edited: &str, disk: &str) -> String {
    if edited == seed || edited.is_empty() {
        return disk.to_string();
    }
    let seed = seed.replace("\r\n", "\n");
    let edited = edited.replace("\r\n", "\n");
    let s: Vec<&str> = seed.split_terminator('\n').collect();
    let e: Vec<&str> = edited.split_terminator('\n').collect();
    let mut from_seed = vec![false; e.len()];
    for (_, j) in lcs_pairs(&s, &e) {
        from_seed[j] = true;
    }

    // Runs of the user's lines, each under the nearest seed heading above it.
    let mut groups: Vec<(Option<&str>, Vec<&str>)> = vec![(None, Vec::new())];
    for (line, seeded) in e.iter().zip(&from_seed) {
        if !seeded {
            groups.last_mut().expect("one group always").1.push(line);
        } else if is_heading(line) {
            groups.push((Some(line), Vec::new()));
        }
    }

    let crlf = disk.contains("\r\n");
    let normalized = disk.replace("\r\n", "\n");
    let trailing_newline = normalized.ends_with('\n');
    let mut lines: Vec<&str> = normalized.split_terminator('\n').collect();
    let mut changed = false;
    for (heading, group) in &groups {
        let Some(first) = group.iter().position(|l| !is_blank(l)) else {
            continue;
        };
        let last = group.iter().rposition(|l| !is_blank(l)).expect("a non-blank line");
        // A line the note already holds is not added again, so adopting the
        // same typed text twice (a stale draft restored after its lines had
        // landed) cannot double it.
        let group: Vec<&str> = group[first..=last]
            .iter()
            .copied()
            .filter(|l| is_blank(l) || !lines.contains(l))
            .collect();
        let Some(first) = group.iter().position(|l| !is_blank(l)) else {
            continue;
        };
        let last = group.iter().rposition(|l| !is_blank(l)).expect("a non-blank line");
        let group = &group[first..=last];
        changed = true;
        match heading.and_then(|h| section_end(&lines, h)) {
            Some(at) => {
                lines.splice(at..at, group.iter().copied());
            }
            None => {
                if lines.last().is_some_and(|l| !is_blank(l)) {
                    lines.push("");
                }
                lines.extend_from_slice(group);
            }
        }
    }
    if !changed {
        return disk.to_string();
    }
    let ending = if crlf { "\r\n" } else { "\n" };
    let mut text = lines.join(ending);
    if trailing_newline && !lines.is_empty() {
        text.push_str(ending);
    }
    text
}

/// A heading line: one or more `#` then a space.
fn is_heading(line: &str) -> bool {
    let rest = line.trim_start_matches('#');
    rest.len() < line.len() && rest.starts_with(' ')
}

/// A heading's identity for matching across versions: trimmed, with `==`
/// highlight marks removed.
fn heading_key(line: &str) -> String {
    line.trim().replace("==", "").trim().to_string()
}

/// Where lines appended to the section headed `heading` go in `lines`: after
/// the section's last non-blank line, before the next heading of any level or
/// the end. `None` when `lines` has no such heading.
fn section_end(lines: &[&str], heading: &str) -> Option<usize> {
    let key = heading_key(heading);
    let start = lines.iter().position(|l| is_heading(l) && heading_key(l) == key)?;
    let next = lines[start + 1..]
        .iter()
        .position(|l| is_heading(l))
        .map_or(lines.len(), |i| start + 1 + i);
    Some(
        lines[start + 1..next]
            .iter()
            .rposition(|l| !is_blank(l))
            .map_or(start + 1, |i| start + 2 + i),
    )
}

/// Matched line pairs of a longest common subsequence of `a` and `b`,
/// as `(index_in_a, index_in_b)`, ascending in both coordinates.
pub(crate) fn lcs_pairs(a: &[&str], b: &[&str]) -> Vec<(usize, usize)> {
    // Trim the common prefix/suffix first: notes usually differ in one small
    // region, and this keeps the DP table tiny in the common case.
    let mut start = 0;
    while start < a.len() && start < b.len() && a[start] == b[start] {
        start += 1;
    }
    let mut end = 0;
    while end < a.len() - start && end < b.len() - start
        && a[a.len() - 1 - end] == b[b.len() - 1 - end]
    {
        end += 1;
    }
    let (am, bm) = (&a[start..a.len() - end], &b[start..b.len() - end]);

    let mut pairs: Vec<(usize, usize)> = (0..start).map(|i| (i, i)).collect();

    // Guard rail, not a tuning knob: a pathological pair of huge, totally
    // rewritten files skips the DP and treats the whole middle as one hunk,
    // which merges coarsely (likely one big conflict) but never wrongly.
    const MAX_CELLS: usize = 4_000_000;
    if !am.is_empty() && !bm.is_empty() && am.len() * bm.len() <= MAX_CELLS {
        let cols = bm.len() + 1;
        let mut table = vec![0u32; (am.len() + 1) * cols];
        for i in (0..am.len()).rev() {
            for j in (0..bm.len()).rev() {
                table[i * cols + j] = if am[i] == bm[j] {
                    table[(i + 1) * cols + j + 1] + 1
                } else {
                    table[(i + 1) * cols + j].max(table[i * cols + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < am.len() && j < bm.len() {
            if am[i] == bm[j] {
                pairs.push((start + i, start + j));
                (i, j) = (i + 1, j + 1);
            } else if table[(i + 1) * cols + j] >= table[i * cols + j + 1] {
                i += 1;
            } else {
                j += 1;
            }
        }
    }

    pairs.extend((0..end).rev().map(|k| (a.len() - 1 - k, b.len() - 1 - k)));
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_unchanged_keeps_ours() {
        let m = merge3("a\nb\n", "a\nb\n", "a\nB\n");
        assert_eq!(m.text, "a\nB\n");
        assert!(m.conflicts.is_empty());
    }

    #[test]
    fn ours_unchanged_takes_disk() {
        let m = merge3("a\nb\n", "a\nB\n", "a\nb\n");
        assert_eq!(m.text, "a\nB\n");
        assert!(m.conflicts.is_empty());
    }

    #[test]
    fn disjoint_edits_combine() {
        // Agent appends at the bottom while we edit the top.
        let base = "top\nmiddle\nbottom\n";
        let disk = "top\nmiddle\nbottom\n* new agent task\n";
        let ours = "top edited\nmiddle\nbottom\n";
        let m = merge3(base, disk, ours);
        assert_eq!(m.text, "top edited\nmiddle\nbottom\n* new agent task\n");
        assert!(m.conflicts.is_empty());
    }

    #[test]
    fn same_line_collision_keeps_disk_and_reports_ours() {
        let m = merge3("x\n", "x disk\n", "x ours\n");
        assert_eq!(m.text, "x disk\n");
        assert_eq!(m.conflicts, vec!["x ours".to_string()]);
    }

    #[test]
    fn identical_change_on_both_sides_is_no_conflict() {
        let m = merge3("a\n", "a\nsame new line\n", "a\nsame new line\n");
        assert_eq!(m.text, "a\nsame new line\n");
        assert!(m.conflicts.is_empty());
    }

    #[test]
    fn simultaneous_insertions_keep_both_in_order() {
        for (base, disk, ours, expected) in [
            ("a\nb\n", "a\ndisk\nb\n", "a\nours\nb\n", "a\ndisk\nours\nb\n"),
            ("a\n", "disk\na\n", "ours\na\n", "disk\nours\na\n"),
            ("a\n", "a\ndisk\n", "a\nours\n", "a\ndisk\nours\n"),
            ("a\n", "a\ndisk\n", "a\nours", "a\ndisk\nours"),
            ("a", "a\ndisk", "a\nours", "a\ndisk\nours"),
            ("", "disk\n", "ours", "disk\nours\n"),
            ("a\n", "a\nsame\n", "a\nsame", "a\nsame"),
            ("a\n\n", "a\ndisk\n\n", "a\nours\n\n", "a\ndisk\nours\n\n"),
        ] {
            let merged = merge3(base, disk, ours);
            assert_eq!(merged.text, expected, "base: {base:?}");
            assert!(merged.conflicts.is_empty(), "base: {base:?}");
        }
    }

    #[test]
    fn newline_edits_merge_without_losing_blank_lines() {
        for (base, disk, ours, expected) in [
            ("a\nb\n", "A\nb\n", "a\nb", "A\nb"),
            ("a\nb", "A\nb", "a\nb\n", "A\nb\n"),
            ("a\nkeep\nb\n\n", "A\nkeep\nb\n\n", "a\nkeep\nB\n\n", "A\nkeep\nB\n\n"),
            ("a\n", "", "A\n", ""),
        ] {
            assert_eq!(merge3(base, disk, ours).text, expected);
        }
    }

    #[test]
    fn edit_under_external_delete_reports_ours() {
        // Disk deleted the line we were editing: nothing of it remains in
        // the merge, but the typed version comes back as a conflict.
        let base = "keep\ndoomed\nkeep2\n";
        let disk = "keep\nkeep2\n";
        let ours = "keep\ndoomed but edited\nkeep2\n";
        let m = merge3(base, disk, ours);
        assert_eq!(m.text, "keep\nkeep2\n");
        assert_eq!(m.conflicts, vec!["doomed but edited".to_string()]);
    }

    #[test]
    fn our_delete_of_externally_changed_lines_is_silent() {
        // We deleted, disk edited: disk wins, and there is no typed text to
        // surface, so no conflict banner.
        let base = "a\ngone\nb\n";
        let disk = "a\ngone edited\nb\n";
        let ours = "a\nb\n";
        let m = merge3(base, disk, ours);
        assert_eq!(m.text, "a\ngone edited\nb\n");
        assert!(m.conflicts.is_empty());
    }

    #[test]
    fn trailing_newline_round_trips() {
        let m = merge3("a", "a", "a\nb");
        assert_eq!(m.text, "a\nb");
        let m = merge3("a\n", "a\n", "a\n");
        assert_eq!(m.text, "a\n");
    }

    #[test]
    fn adopting_the_same_typed_lines_twice_adds_them_once() {
        let seed = "### Todays Tasks\n\n### Daily Notes\n\n";
        let edited = "### Todays Tasks\n\n### Daily Notes\nRang the plumber\nBoiler part is ordered\n";
        let disk = "### Todays Tasks\n* Post the letter\n\n### Daily Notes\n\n### Desk\n- Waiting on you: 0\n";
        let once = adopt_seeded(seed, edited, disk);
        assert!(once.contains("### Daily Notes\nRang the plumber\nBoiler part is ordered\n"), "{once}");
        assert_eq!(adopt_seeded(seed, edited, &once), once);
    }

    // ---- merge3_keep_both --------------------------------------------------

    #[test]
    fn keep_both_keeps_two_insertions_at_one_point_disk_first_without_duplicates() {
        let base = "### Notes\nfirst\n\n### Desk\n";
        let disk = "### Notes\nfirst\nfrom disk\nshared line\n\n### Desk\n";
        let ours = "### Notes\nfirst\nshared line\nfrom ours\n\n### Desk\n";
        let m = merge3_keep_both(base, disk, ours);
        assert_eq!(m.text, "### Notes\nfirst\nfrom disk\nshared line\nfrom ours\n\n### Desk\n");
        assert!(m.conflicts.is_empty());
    }

    #[test]
    fn keep_both_keeps_our_blank_lines_only_between_our_kept_lines() {
        let base = "a\n";
        let disk = "a\nd\n";
        let ours = "a\n\no1\n\no2\n\n";
        let m = merge3_keep_both(base, disk, ours);
        assert_eq!(m.text, "a\nd\no1\n\no2\n");
        assert!(m.conflicts.is_empty());
        // Nothing of ours but blank lines and lines disk already has: disk alone.
        let m = merge3_keep_both("a\n", "a\nd\n", "a\n\nd\n");
        assert_eq!(m.text, "a\nd\n");
        assert!(m.conflicts.is_empty());
    }

    #[test]
    fn keep_both_on_an_empty_base_is_disk_then_our_new_lines() {
        let disk = "### Todays Tasks\n* Water the plants\n\n### Daily Notes\n";
        let ours = "### Daily Notes\nPicked up the parcel\n";
        let m = merge3_keep_both("", disk, ours);
        assert_eq!(m.text, "### Todays Tasks\n* Water the plants\n\n### Daily Notes\nPicked up the parcel\n");
        assert!(m.conflicts.is_empty());
    }

    #[test]
    fn keep_both_leaves_a_same_line_collision_exactly_as_merge3() {
        for (base, disk, ours) in [
            ("x\n", "x disk\n", "x ours\n"),
            ("keep\ndoomed\nkeep2\n", "keep\nkeep2\n", "keep\ndoomed but edited\nkeep2\n"),
            ("a\ngone\nb\n", "a\ngone edited\nb\n", "a\nb\n"),
        ] {
            let plain = merge3(base, disk, ours);
            let both = merge3_keep_both(base, disk, ours);
            assert_eq!(both.text, plain.text, "{base:?}");
            assert_eq!(both.conflicts, plain.conflicts, "{base:?}");
        }
        let m = merge3_keep_both("x\n", "x disk\n", "x ours\n");
        assert_eq!(m.text, "x disk\n");
        assert_eq!(m.conflicts, vec!["x ours".to_string()]);
    }

    #[test]
    fn keep_both_leaves_adjacent_non_colliding_edits_exactly_as_merge3() {
        for (base, disk, ours, expected) in [
            (
                "top\nmiddle\nbottom\n",
                "top\nmiddle\nbottom\n* new agent task\n",
                "top edited\nmiddle\nbottom\n",
                "top edited\nmiddle\nbottom\n* new agent task\n",
            ),
            ("a\nb\nc\n", "A\nb\nc\n", "a\nB\nc\n", "A\nB\nc\n"),
            ("a\nb\n", "a\nB\n", "a\nb\n", "a\nB\n"),
        ] {
            let plain = merge3(base, disk, ours);
            let both = merge3_keep_both(base, disk, ours);
            assert_eq!(both.text, expected, "{base:?}");
            assert!(both.conflicts.is_empty(), "{base:?}");
            assert_eq!(both.text, plain.text, "{base:?}");
            assert_eq!(both.conflicts, plain.conflicts, "{base:?}");
        }
        // Edits to neighbouring lines that do not touch the same line merge.
        let m = merge3_keep_both("a
b
c
d
", "A
b
c
d
", "a
b
c
D
");
        assert_eq!(m.text, "A
b
c
D
");
        assert!(m.conflicts.is_empty());
    }

    // ---- neighbouring changes ----------------------------------------------

    /// Both merges give `expected` and report nothing.
    fn both_merge_clean(base: &str, disk: &str, ours: &str, expected: &str) {
        for (name, m) in [
            ("merge3", merge3(base, disk, ours)),
            ("merge3_keep_both", merge3_keep_both(base, disk, ours)),
        ] {
            assert_eq!(m.text, expected, "{name}");
            assert!(m.conflicts.is_empty(), "{name}: {:?}", m.conflicts);
        }
    }

    #[test]
    fn f4_a_line_added_directly_under_the_line_he_is_changing() {
        both_merge_clean(
            "### Todays Tasks\n* one\n* call Sam\n\n### Daily Notes\n",
            "### Todays Tasks\n* one\n* call Sam\n* agent line\n\n### Daily Notes\n",
            "### Todays Tasks\n* one\n* call Sam about the boiler\n\n### Daily Notes\n",
            "### Todays Tasks\n* one\n* call Sam about the boiler\n* agent line\n\n### Daily Notes\n",
        );
    }

    #[test]
    fn l5_5_neighbouring_ticks() {
        both_merge_clean(
            "* a\n* b\n",
            "* [x] a\n* b\n",
            "* a\n* [x] b\n",
            "* [x] a\n* [x] b\n",
        );
    }

    #[test]
    fn p05_neighbouring_ticks() {
        both_merge_clean(
            "* [ ] A\n* [ ] B\n",
            "* [ ] A\n* [x] B\n",
            "* [x] A\n* [ ] B\n",
            "* [x] A\n* [x] B\n",
        );
    }

    #[test]
    fn p05_edit_beside_an_added_line() {
        both_merge_clean(
            "* [ ] A\n",
            "* [ ] A\n* [ ] new\n",
            "* [x] A\n",
            "* [x] A\n* [ ] new\n",
        );
    }

    #[test]
    fn x1_a_line_he_deleted_comes_back_when_an_agent_adds_next_to_it() {
        both_merge_clean(
            "* a\n* b\n",
            "* a\n* agent\n* b\n",
            "* b\n",
            "* agent\n* b\n",
        );
        // The same with the sides swapped, and with the new line above.
        both_merge_clean("* a\n* b\n", "* b\n", "* a\n* mine\n* b\n", "* mine\n* b\n");
        both_merge_clean("* a\n* b\n", "* a\n* agent\n* b\n", "* a\n", "* a\n* agent\n");
    }

    // ---- repeated lines under merge3_keep_both -----------------------------

    fn keep_both_clean(base: &str, disk: &str, ours: &str, expected: &str) {
        let m = merge3_keep_both(base, disk, ours);
        assert_eq!(m.text, expected);
        assert!(m.conflicts.is_empty(), "{:?}", m.conflicts);
    }

    #[test]
    fn p11_same_line_under_two_headings() {
        keep_both_clean(
            "",
            "# Mon\n- Call Sam\n",
            "# Mon\n- Post\n# Tue\n- Call Sam\n",
            "# Mon\n- Call Sam\n- Post\n# Tue\n- Call Sam\n",
        );
    }

    #[test]
    fn p11_code_fence() {
        keep_both_clean(
            "",
            "```\na\n```\n",
            "```\nb\n```\n",
            "```\na\n```\n```\nb\n```\n",
        );
    }

    #[test]
    fn p11_inserts_into_an_existing_note() {
        keep_both_clean(
            "# Day\n",
            "# Day\n## Work\n- Call Sam\n",
            "# Day\n## Home\n- Call Sam\n",
            "# Day\n## Work\n- Call Sam\n## Home\n- Call Sam\n",
        );
    }

    #[test]
    fn keep_both_leaves_out_only_the_run_at_the_join() {
        // Both sides open with the same line: once, even when disk also ends
        // with the line we open with.
        keep_both_clean("", "* a\n* b\n* a\n", "* a\n* c\n", "* a\n* b\n* a\n* c\n");
        // The longer run wins: disk ends with both of our first two lines.
        keep_both_clean("", "* a\n* x\n* a\n* b\n", "* a\n* b\n* c\n", "* a\n* x\n* a\n* b\n* c\n");
        // Blank lines do not break a run.
        keep_both_clean("", "* x\n* a\n* b\n", "* a\n\n* b\n\n* c\n", "* x\n* a\n* b\n* c\n");
        // A repeat that is not where the two sides meet stays.
        keep_both_clean("", "* a\n* b\n", "* c\n* a\n", "* a\n* b\n* c\n* a\n");
        // Ours sits under the note's first heading, disk's under a new one.
        keep_both_clean(
            "# Day\n",
            "# Day\n## Work\n- Call Sam\n",
            "# Day\n- Call Sam\n",
            "# Day\n## Work\n- Call Sam\n- Call Sam\n",
        );
    }

    #[test]
    fn keep_both_leaves_out_a_code_block_whole_or_not_at_all() {
        // The same block at the join is not typed twice.
        keep_both_clean(
            "",
            "* x\n```sh\nls\n```\n",
            "```sh\nls\n```\n* mine\n",
            "* x\n```sh\nls\n```\n* mine\n",
        );
        // A shared start that stops inside a block goes back to before it.
        keep_both_clean(
            "",
            "* x\n```\nls\nmake\n```\n",
            "* x\n```\nls\ncargo\n```\n",
            "* x\n```\nls\nmake\n```\n```\nls\ncargo\n```\n",
        );
        // Disk's closing fence is not our opening one.
        keep_both_clean("", "~~~\na\n~~~\n", "~~~\nb\n~~~\n", "~~~\na\n~~~\n~~~\nb\n~~~\n");
    }

    #[test]
    fn two_sides_that_removed_one_of_two_equal_lines_keep_the_other() {
        // Disk also changed the line above, so each side's comparison takes a
        // different one of the two equal lines for the removed one.
        let (base, disk, ours) = ("* p\n* a\n* a\n* z\n", "* P\n* a\n* z\n", "* p\n* a\n* z\n");
        for m in [merge3(base, disk, ours), merge3_keep_both(base, disk, ours)] {
            assert_eq!(m.text, "* P\n* a\n* z\n");
            assert_eq!(m.conflicts, vec!["* p\n* a".to_string()]);
        }
    }

    // ---- random merges -----------------------------------------------------

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    /// A line that several places in a note may hold, a blank one included.
    fn common_line(r: &mut Rng) -> String {
        ["", "", "* call Sam", "* post", "- note", "## Work", "## Home", "---"][r.below(8)].into()
    }

    fn code_block(r: &mut Rng) -> Vec<String> {
        ["```", ["ls", "make"][r.below(2)], "```"].map(String::from).to_vec()
    }

    fn random_note(r: &mut Rng) -> Vec<String> {
        let mut lines = Vec::new();
        for _ in 0..r.below(6) {
            match r.below(5) {
                0 => lines.extend(code_block(r)),
                _ => lines.push(common_line(r)),
            }
        }
        lines
    }

    /// One to three edits to `base`: repeated lines, lines nothing else holds
    /// (`tag` and `n`), whole code blocks, changed lines and removed lines.
    fn random_edits(r: &mut Rng, base: &[String], tag: &str, n: &mut usize) -> Vec<String> {
        let mut lines = base.to_vec();
        for _ in 0..1 + r.below(3) {
            *n += 1;
            let at = r.below(lines.len() + 1);
            match r.below(8) {
                0 | 1 => lines.insert(at, common_line(r)),
                2 => lines.insert(at, format!("{tag}{n}")),
                3 => {
                    let block = code_block(r);
                    lines.splice(at..at, block);
                }
                4 | 5 if at < lines.len() => lines[at] = format!("{} {tag}{n}", lines[at]),
                6 if at < lines.len() => {
                    lines.remove(at);
                }
                7 if at < lines.len() => {
                    let end = (at + 1 + r.below(3)).min(lines.len());
                    lines.drain(at..end);
                }
                _ => {}
            }
        }
        lines
    }

    fn note_text(lines: &[String]) -> String {
        lines.iter().map(|l| format!("{l}\n")).collect()
    }

    /// The non-blank lines of `side` a merge has to keep: all but the base
    /// lines the `other` side removed.
    fn owed<'a>(base: &[&str], side: &[&'a str], other: &[&str]) -> Vec<&'a str> {
        let mut kept_by_other = vec![false; base.len()];
        for (i, _) in lcs_pairs(base, other) {
            kept_by_other[i] = true;
        }
        let mut owed = vec![true; side.len()];
        for (i, j) in lcs_pairs(base, side) {
            owed[j] = kept_by_other[i];
        }
        side.iter().zip(owed).filter(|(l, owed)| *owed && !is_blank(l)).map(|(l, _)| *l).collect()
    }

    fn holds_in_order(text: &str, lines: &[&str]) -> bool {
        let mut rest = text.lines();
        lines.iter().all(|l| rest.any(|t| t == *l))
    }

    #[test]
    fn random_merges_lose_no_line_without_a_report() {
        let mut r = Rng(0x9E37_79B9_7F4A_7C15);
        let mut n = 0;
        let (mut clean, mut reported) = (0, 0);
        for _ in 0..100_000 {
            let base = random_note(&mut r);
            let disk = note_text(&random_edits(&mut r, &base, "disk", &mut n));
            let ours = note_text(&random_edits(&mut r, &base, "ours", &mut n));
            let base = note_text(&base);
            let [b, d, o] = [&base, &disk, &ours].map(|t| t.lines().collect::<Vec<_>>());
            let (from_disk, from_ours) = (owed(&b, &d, &o), owed(&b, &o, &d));
            for (name, m) in [
                ("merge3", merge3(&base, &disk, &ours)),
                ("merge3_keep_both", merge3_keep_both(&base, &disk, &ours)),
            ] {
                let case = || {
                    format!(
                        "{name}\nbase {base:?}\ndisk {disk:?}\nours {ours:?}\ntext {:?}\nconflicts {:?}",
                        m.text, m.conflicts
                    )
                };
                assert!(holds_in_order(&m.text, &from_disk), "a disk line is gone: {}", case());
                if m.conflicts.is_empty() {
                    clean += 1;
                    // In order, so a repeated line counts once for each place
                    // it was in, and a code block keeps both its fences.
                    assert!(holds_in_order(&m.text, &from_ours), "a line of ours is gone: {}", case());
                } else {
                    reported += 1;
                    let count = |l: &str| {
                        let all = m.text.lines().chain(m.conflicts.iter().flat_map(|c| c.lines()));
                        all.filter(|t| *t == l).count()
                    };
                    for l in &from_ours {
                        let owed = from_ours.iter().filter(|x| *x == l).count();
                        assert!(count(l) >= owed, "{l:?} went unreported: {}", case());
                    }
                }
            }
        }
        assert!(clean > 10_000 && reported > 10_000, "{clean} clean, {reported} reported");
    }

    // ---- adopt_seeded ------------------------------------------------------

    const SEED: &str = "### Todays Tasks\n\n### Daily Notes\n\n";

    #[test]
    fn typed_lines_on_a_blank_day_land_at_the_end_of_their_section() {
        let edited = "### Todays Tasks\n\n### Daily Notes\n* Call the plumber about the leak\n* Buy stamps\n\n";
        let disk = "### Todays Tasks\n* Water the plants\n\n### Daily Notes\nMorning walk by the river\n\n### Desk\n- Sorted the post\n- Reviewed the garden plan\n";
        assert_eq!(
            adopt_seeded(SEED, edited, disk),
            "### Todays Tasks\n* Water the plants\n\n### Daily Notes\nMorning walk by the river\n* Call the plumber about the leak\n* Buy stamps\n\n### Desk\n- Sorted the post\n- Reviewed the garden plan\n"
        );
    }

    #[test]
    fn a_highlighted_heading_on_disk_still_matches() {
        let edited = "### Todays Tasks\n\n### Daily Notes\n* Buy stamps\n\n";
        let disk = "### Todays Tasks\n\n### ==Daily Notes==\nMorning walk\n\n### Desk\n- Sorted the post\n";
        assert_eq!(
            adopt_seeded(SEED, edited, disk),
            "### Todays Tasks\n\n### ==Daily Notes==\nMorning walk\n* Buy stamps\n\n### Desk\n- Sorted the post\n"
        );
    }

    #[test]
    fn a_heading_missing_on_disk_appends_after_one_blank_line() {
        let edited = "### Todays Tasks\n\n### Daily Notes\n* Buy stamps\n\n";
        let disk = "### Todays Tasks\n* Water the plants\n\n### Desk\n- Sorted the post\n";
        assert_eq!(
            adopt_seeded(SEED, edited, disk),
            "### Todays Tasks\n* Water the plants\n\n### Desk\n- Sorted the post\n\n* Buy stamps\n"
        );
    }

    #[test]
    fn an_untouched_or_empty_seed_returns_disk_unchanged() {
        let disk = "### Todays Tasks\r\n* Water the plants\r\n";
        assert_eq!(adopt_seeded(SEED, SEED, disk), disk);
        assert_eq!(adopt_seeded(SEED, "", disk), disk);
    }

    #[test]
    fn adoption_keeps_disk_line_endings_and_trailing_newline_state() {
        let edited = "### Todays Tasks\n* Water the plants\n\n### Daily Notes\n\n";
        let disk = "### Todays Tasks\r\nMorning walk\r\n\r\n### Desk";
        assert_eq!(
            adopt_seeded(SEED, edited, disk),
            "### Todays Tasks\r\nMorning walk\r\n* Water the plants\r\n\r\n### Desk"
        );
        // Lines typed above the first heading form a group with no heading.
        let edited = "Before anything\n### Todays Tasks\n\n### Daily Notes\n\n";
        assert_eq!(
            adopt_seeded(SEED, edited, "### Desk\n- Sorted the post\n"),
            "### Desk\n- Sorted the post\n\nBefore anything\n"
        );
        // A seed line the user changed counts as theirs; one they deleted is ignored.
        let edited = "### Todays Tasks\n\n### Daily Notes (call day)\n";
        assert_eq!(
            adopt_seeded(SEED, edited, "### Todays Tasks\n* Water the plants\n"),
            "### Todays Tasks\n* Water the plants\n### Daily Notes (call day)\n"
        );
    }
}
