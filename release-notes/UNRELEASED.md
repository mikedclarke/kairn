# Unreleased

Draft notes for the next Kairn release.

Keep this user-facing. Commits are the complete raw ledger; this file is for changes that
should be remembered when the next release is curated. Copy rules (these notes publish
verbatim to CHANGELOG.md and the GitHub release, which serves as the public changelog):
one short sentence per bullet stating the change; no usage tips, no background, no
restating the same fact twice; no em dashes. Rewrite to this standard before releasing.

## Added

<!-- New user-visible capabilities. -->

## Improved

<!-- Refinements to existing workflows, reliability, performance, or UX. -->

## Fixed

<!-- Bugs that no longer happen. -->

- The caret and selection stay with their text when an open note changes from outside.
- Cmd+Z takes back only your own edits, never a change made by an agent or another device.
- Undoing after a drag no longer crashes Kairn, garbles the note, or loses a task.
- Ticking a task above the cursor no longer moves the cursor away from its text.
- Typing after dragging a line goes into its text instead of in front of its checkbox.
- A blank day's template is fitted into the real note when it arrives, instead of doubling its headings.
- Edits to neighbouring lines both stand when a note changes from outside while you type.
- A line you delete stays deleted when another line is added next to it.
