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

- Search lists whole words before matches inside longer words.
- Search results in the switcher show the words around the match.
- `kairn search` says how many notes matched when it shows only some of them.
- The day heading shows the year when it is not the current one.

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
- Closing the switcher, quick capture or a menu gives the keyboard back to where you were typing.
- Opening a note or a day from the switcher puts the cursor in it.
- Shortcuts work as soon as Kairn opens, after a layout change, and after the Back row in Settings.
- The Back row in Settings saves the open note first, as Escape does.
- Typing an accent with Option and a letter no longer crashes Kairn.
- An accent left half typed is saved.
- Notes are saved at least every five seconds while you type without a pause.
- Quitting from the Dock, logging out or restarting saves the open note.
- Dragging a timeline block late in the day, or one that fills the day, no longer crashes Kairn.
- A timeline block that runs past midnight keeps its length when moved and is drawn to the end of the day.
- Sending a line to Reminders or Calendar twice, or holding the keys down, creates one entry and removes one line.
- Sending a line to Reminders or Calendar no longer crashes Kairn when the next line starts with a similar emoji or quote mark.
- When a note cannot be saved but its text is in a recovery copy, you can choose to leave anyway.
- A note that another program is writing at that moment is tried again before an error is shown.
- A link in a note that is not a web or mail address asks before it opens.
- Quitting no longer types Return and Ctrl+D into open terminals.
- Search finds a word inside notes however many titles match it.
- A date typed without a year means the nearest one, so "jan 5" in December is next month.
- A month and a year, such as "jan 2027", is no longer taken for a day in the year 27.
- Pressing Enter quickly in the switcher opens what you typed, not an earlier result.
- Up and Down move one row on screen inside a wrapped paragraph and keep their column.
- Home, End, Cmd+Left and Cmd+Right go to the edge of the row on screen, and a second press goes to the edge of the whole line.
- A paragraph taller than the window no longer scrolls the cursor out of view.
