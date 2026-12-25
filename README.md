# Kairn

[![release](https://img.shields.io/github/v/release/mikedclarke/kairn)](https://github.com/mikedclarke/kairn/releases)
[![license](https://img.shields.io/badge/license-MIT-green)](LICENSE)
[![platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Linux-blue)](#build-and-run)

Your notes and terminals in one calm, native window.

Kairn is a notes and tasks app with real terminal sessions. Plan the day, run the work, and capture what you learned without switching apps.

Prefer just the notes? Turn sessions off in Settings and Kairn becomes a focused, open-source notes and tasks app: a NotePlan-style daily planner on plain markdown.

All plain markdown files on disk. Built in Rust on [GPUI](https://www.gpui.rs). One codebase for
macOS and Linux. Not Electron.

![A daily note, tasks, and month calendar beside a terminal running the kairn CLI, with a live agent feed](docs/hero.png)

## Why

If you work with coding agents, your day is split between terminals where the agents run and notes where the plans, context, and decisions live.

Kairn puts them on one surface. Notes are plain markdown on disk, so an agent needs
no importer, sync bridge, or API key to read them. The `kairn` CLI gives agents tasks, capture, search, and backlinks with JSON output and honest exit codes. The app, CLI, and sync share a write lock; editor saves merge changes and preserve conflicting text in separate files.

No cloud, no accounts, no database. Just a folder of markdown.

## Features

### Notes and editing

- Daily, weekly, and monthly notes with templates; a month calendar, a week strip, and a day timeline built from time-blocked lines (`09:00 standup`, `14:00-15:30 call`) that you can drag to reschedule
- One continuous markdown editor: live styling as you type, syntax markers hidden except on the cursor line, no separate edit mode
- Wiki links, #tags, @mentions, date refs, highlights, bold/italic, markdown links, and bare URLs, all clickable; missing wiki-link targets are created on click
- Paste a bare web link and it fetches the page title in the background, turning the URL into a `[title](url)` markdown link
- Linked mentions under every note: each line elsewhere that links to it
- Full editing: selection, clipboard, undo/redo, IME, list continuation, drag handles to reorder lines
- Organise the sidebar by dragging: drop a note or folder onto another folder to move it, with the target highlighted as you hover and undo on the move
- Autosave merges against the file on disk and preserves conflicting text in visible recovery copies. Kairn writers lock from read through replacement; other editors do not take this lock, so avoid simultaneous saves from external tools. The lock is a hidden `.<name>.kairn-lock` file beside each note, and a save that fails keeps its text in a recovery folder next to the app's settings.
- A watched notes folder: changes from outside the app appear live
- Honest failure states: an unmounted notes folder blocks the pane rather than showing a convincing empty vault; sync conflict copies get a banner with one-click open

![The sidebar calendar switching between a day grid, a week picker, and a months grid, each opening its own note](docs/calendar.gif)

### Tasks

- NotePlan task syntax: `* task`, `+ checklist`, `[ ]`/`[x]`/`[>]`/`[-]`, `!`/`!!`/`!!!` priority
- Real due dates: a `>2026-08-12` token means due that day, daily-note tasks default to their day, and dated tasks from any note join the views
- Today / Open / Overdue views with live counts and click-through to the source note
- Click a checkbox anywhere to complete it (writes `[x]` back to disk in the line's own style)
- Drag any line by its handle: reorder within the note (sub-lines travel along), or drop it on a week-strip day, calendar day, or the day timeline to move it there; hold over a day to file it under one of that note's headings. Select several tasks first and they all travel together
- Undo covers moves, in-note reorders, and timeline retimes
- Calendar and week-strip indicators for open, done, and overdue days

![Dragging a task by its handle onto another day in the week strip, moving it into that day's note](docs/tasks.gif)

### Terminal

- Real PTY terminals beside your notes: resizable split, full-screen toggle, multiple sessions with live busy indicators, saved SSH hosts
- Full-fidelity emulation on the alacritty engine: true colour, scrollback, application cursor mode, OSC 52 clipboard (each session asks once before a program can replace the clipboard), bracketed paste, SGR mouse reporting (click, drag, and all three buttons, so TUI apps are fully clickable), focus reporting
- Per-theme terminal palettes and font, live font-size zoom
- Optional: turn sessions off in Settings for a notes-only Kairn, with no terminal pane, split or terminal layouts, and no session controls; your notes are untouched and turning it back on restores everything

![The terminal at full width running the kairn CLI, with the notes sidebar alongside](docs/terminal.png)

### Agents

- The `kairn` CLI is the agent surface: read, search, and append to notes, edit single lines safely, work tasks (list, add, complete, carry forward), all with `--json` output and stable exit codes designed for models reading `--help`
- Every CLI write is logged to `.kairn/activity.jsonl` in the vault (so it syncs), and the app shows the feed live in an Agents sidebar section, with named actors via `--actor` / `$KAIRN_ACTOR`
- Same core and write lock: CLI edits coordinate with the editor and sync

![The kairn CLI writing to notes while the Agents sidebar and the note update the moment each command runs](docs/agents.gif)

### Capture and navigation

- Quick capture chord: one overlay, one field, appends to today's note
- A jump switcher for sessions, days, and notes: fuzzy titles, full-text search with snippets, and date-shaped queries (`aug 12`, `tomorrow`, `2026-W32`)
- Writing mode: the note at a comfortable measure, nothing else

![The jump switcher searching notes, days, weeks, and months at once, with snippets](docs/switcher.gif)

### Theming and settings

- Built-in themes (Menlo, Menlo Black, Ocean, Sage, Sage Light, Rose, Forest) picked from a searchable dropdown, plus custom themes as JSON files in the vault (`.kairn/themes/*.json`), overriding any subset of palette, fonts, and terminal colours; see [docs/themes.md](docs/themes.md)
- A full-page Settings screen: sections in a left rail, one scrolling column, changes applied on close
- Searchable font pickers for interface, editor, and terminal; editor text size setting
- Settings survive corruption: a malformed settings file is backed up and can never silently wipe your configuration

![Kairn in the Sage Light theme, showing that it is not a dark-only app](docs/themes.png)

### Your files, your vault

- Plain markdown on disk. No database, no lock-in, no servers, no telemetry.
- A Library section browses and edits folders from anywhere on disk beside your vault: create, rename, and delete files and folders, and drag a file or folder onto another folder to move it; markdown and code open in the editor, images inline with a gallery strip, everything else as a details card
- NotePlan-compatible vault layout: point Kairn at an existing NotePlan directory and both apps read and write the same files (`Calendar/` for period notes, `Notes/` for everything else, `@Trash` soft delete, `@Templates/Daily.md`)
- Local-first: sync belongs to Syncthing (or any file sync); remote machines are an SSH session away
- Kairn on your phone: a mobile app in private testing that carries the whole desktop across, from the notes vault and Library to live sync, capture, and SSH terminal sessions. Full parity is the goal; not yet publicly available.

## The `kairn` CLI

```text
kairn today                 Print today's daily note
kairn note <title>          Print a note by title, date, or period (2026-W32)
kairn tasks                 List open tasks by due date (--today, --overdue; --done for completed)
kairn add <text>            Add a task to a daily note (--date, --section)
kairn done <match>          Complete the matching open task
kairn capture <text>        Append a line to today's note
kairn append <note> <text>  Append text to any note (--section targets or creates a section)
kairn edit <note> --find X  Replace, extend, or delete the one matching line
kairn section <note> <h>    Replace, create, or delete one heading's block (--replace -, --create, --before, --after, --delete)
kairn carry                 Move overdue tasks from past days into today (--dry-run, --from)
kairn search <query>        Fuzzy title + full-text search
kairn recent                List notes by modification time, newest first (--days)
kairn backlinks <title>     Lines elsewhere that link to a note
```

Note arguments resolve like wiki links: a title, an ISO date, a period, or the words
today, tomorrow, and yesterday. Global flags: `--root <dir>` (or `$KAIRN_ROOT`),
`--json`, `--actor <name>`. Exit codes are part of the interface: 0 success, 1 failure,
2 bad usage, 3 no match, 4 ambiguous (nothing was changed).

Line edits re-verify their target against the file on disk and refuse ambiguous
matches. Kairn writers share a lock and replace files atomically; a busy file returns
an error so the caller can retry. `carry` previews with
`--dry-run` and only looks back 14 days unless told otherwise. `section` rewrites one
heading's block (the heading through the line before the next heading of the same or
higher level) as a unit and writes nothing when the block already matches, so a script
or agent can keep a status block in a note current without touching the rest of it.

## Install

Download the latest build for your platform from the
[releases page](https://github.com/mikedclarke/kairn/releases):

- **macOS**: open `Kairn-<version>.dmg` and drag Kairn to Applications. The build is signed and notarized, so it opens without a Gatekeeper prompt. Universal binary (Apple Silicon and Intel), macOS 15 or later.
- **Linux**: the `.AppImage` runs on any distribution (`chmod +x` it, then run); the `.deb` installs on Debian and Ubuntu (`sudo dpkg -i kairn_<version>_amd64.deb`). The `.deb` also adds Kairn to your application launcher; the `.AppImage` does not.

To use the `kairn` CLI from any terminal, open Settings → General and click **Install kairn
command**, which links the bundled CLI onto your PATH. The `.deb` already installs the
`kairn` CLI on PATH for you.

## Build and run

To build from source instead of installing a release:

Rust stable via [rustup](https://rustup.rs); edition 2024 needs a 2025+ toolchain.

**macOS** (Xcode or command-line tools):

```sh
cargo run                        # the app
cargo run -p kairn-cli -- today  # the CLI
```

**Linux** (GPUI renders via Vulkan; Wayland/X11 and fontconfig headers required).
Debian/Ubuntu:

```sh
sudo apt install build-essential cmake clang libfontconfig-dev libwayland-dev \
  libx11-xcb-dev libxkbcommon-x11-dev libvulkan1 mesa-vulkan-drivers libasound2-dev \
  libzstd-dev libssl-dev
cargo run
```

Fedora equivalents: `gcc clang cmake fontconfig-devel wayland-devel libxcb-devel
libxkbcommon-x11-devel vulkan-loader alsa-lib-devel libzstd-devel openssl-devel` plus
Mesa Vulkan drivers.

Keyboard chords use Cmd on macOS and Ctrl+Shift for letters on Linux (so the shell keeps
Ctrl+J and friends); the full reference lives in Settings → Keybinds.

## Contributing, changelog, license

- [CONTRIBUTING.md](CONTRIBUTING.md) for issues and pull requests
- [CHANGELOG.md](CHANGELOG.md) and [release-notes/UNRELEASED.md](release-notes/UNRELEASED.md) for what's shipping
- [MIT](LICENSE) licensed. The terminal builds on a vendored fork of [gpui-terminal](https://github.com/zortax/gpui-terminal) (MIT/Apache-2.0) over the [alacritty_terminal](https://github.com/alacritty/alacritty) engine.
