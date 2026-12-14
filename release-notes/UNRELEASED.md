# Unreleased

Draft notes for the next Kairn release.

Keep this user-facing. Commits are the complete raw ledger; this file is for changes that
should be remembered when the next release is curated. Copy rules (these notes publish
verbatim to CHANGELOG.md and the GitHub release, which serves as the public changelog):
one short sentence per bullet stating the change; no usage tips, no background, no
restating the same fact twice; no em dashes. Rewrite to this standard before releasing.

## Added

<!-- New user-visible capabilities. -->

- On the Mac, the day's Apple Calendar events show above the daily note and in the sidebar timeline.
- On the Mac, Apple Reminders due on a day show on that day and can be ticked off from Kairn.
- On the Mac, Send to Reminders turns a task in a note into an Apple reminder with its date and time.
- On the Mac, Send to Calendar turns a timed line in a note into an Apple Calendar event.

## Improved

<!-- Refinements to existing workflows, reliability, performance, or UX. -->

- `kairn append` and `kairn section --create` start a week, month, quarter or year note that does not exist yet.

## Fixed

<!-- Bugs that no longer happen. -->

- The jump switcher understands today, tomorrow and yesterday.
