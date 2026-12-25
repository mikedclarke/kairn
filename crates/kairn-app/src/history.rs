//! The workspace's structural undo history: mutations that cross file
//! boundaries (a block dragged to another day's note, a timeline retime),
//! which the per-note buffer undo cannot represent. Each op stores enough
//! to invert itself on disk with content verification, so an undo landing
//! after an external edit (agent, sync, the other machine) refuses quietly
//! instead of guessing.
//!
//! The undo chord is owned by the workspace, which orders these ops against
//! the note buffer's own undo steps by timestamp: whichever the user did
//! most recently is what Cmd+Z takes back.

use std::path::PathBuf;

pub(crate) enum VaultOp {
    /// A block moved from one note to another.
    Transfer {
        ms: u64,
        /// The note the block was removed from.
        from: PathBuf,
        /// The note the block was inserted into.
        to: PathBuf,
        /// The exact text moved (several dragged blocks arrive joined):
        /// the verification token for both directions.
        block: String,
        /// Line index the block started at in `from`; undo puts it back
        /// there.
        from_line_idx: usize,
        /// Line index the block landed at in `to`; redo aims there again.
        to_line_idx: usize,
    },
    /// A timeline drag rewrote one line's time range in place.
    Retime {
        ms: u64,
        path: PathBuf,
        line_idx: usize,
        /// The raw line before and after the retime; each direction
        /// verifies against the side it expects to find.
        before: String,
        after: String,
    },
    /// A note or library file/folder dragged into another folder. Both ends
    /// are full paths; the item at one is expected to be absent and the other
    /// present, so an undo landing after it moved again refuses quietly
    /// rather than clobbering. `library` picks the tree the move belongs to,
    /// so undo/redo restore the right pane and reload the right side.
    PathMove {
        ms: u64,
        /// Where the item started (and where undo returns it).
        src: PathBuf,
        /// Where the item landed (and where redo sends it again).
        dest: PathBuf,
        /// A library move (vs a Notes-tree move).
        library: bool,
    },
}

impl VaultOp {
    pub fn ms(&self) -> u64 {
        match self {
            VaultOp::Transfer { ms, .. }
            | VaultOp::Retime { ms, .. }
            | VaultOp::PathMove { ms, .. } => *ms,
        }
    }
}

/// Which history the undo chord takes its next step from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum UndoTarget {
    /// The open note's own steps.
    Note,
    /// The drags and moves in [`VaultHistory`].
    Vault,
    Nothing,
}

/// Take the newest step back, given the times of the note's newest step, of
/// the newest step the note had to forget, and of the newest drag. A drag
/// counts only when it is newer than both of the note's: reaching past a
/// forgotten step would take back older work in place of the newest.
pub(crate) fn undo_target(
    buffer_ms: Option<u64>,
    forgotten_ms: Option<u64>,
    vault_ms: Option<u64>,
) -> UndoTarget {
    if vault_ms > buffer_ms.max(forgotten_ms) {
        UndoTarget::Vault
    } else if buffer_ms.is_some() {
        UndoTarget::Note
    } else {
        UndoTarget::Nothing
    }
}

#[derive(Default)]
pub(crate) struct VaultHistory {
    undo: Vec<VaultOp>,
    redo: Vec<VaultOp>,
}

impl VaultHistory {
    /// Record a fresh op. Anything undone and not redone stops being
    /// reachable, matching buffer-undo semantics.
    pub fn push(&mut self, op: VaultOp) {
        self.undo.push(op);
        self.redo.clear();
    }

    pub fn last_undo_ms(&self) -> Option<u64> {
        self.undo.last().map(VaultOp::ms)
    }

    pub fn last_redo_ms(&self) -> Option<u64> {
        self.redo.last().map(VaultOp::ms)
    }

    pub fn pop_undo(&mut self) -> Option<VaultOp> {
        self.undo.pop()
    }

    pub fn pop_redo(&mut self) -> Option<VaultOp> {
        self.redo.pop()
    }

    /// An op that was just inverted on disk moves to the redo side.
    pub fn push_undone(&mut self, op: VaultOp) {
        self.redo.push(op);
    }

    /// An op that was just re-applied moves back to the undo side.
    pub fn push_redone(&mut self, op: VaultOp) {
        self.undo.push(op);
    }
}

#[cfg(test)]
mod tests {
    use super::{UndoTarget, undo_target};

    #[test]
    fn undo_takes_the_newest_work_and_never_reaches_past_a_forgotten_step() {
        use UndoTarget::{Note, Nothing, Vault};
        for (buffer, forgotten, vault, expected) in [
            (None, None, None, Nothing),
            (Some(1000), None, None, Note),
            (None, None, Some(1000), Vault),
            (Some(1000), None, Some(2000), Vault),
            (Some(2000), None, Some(1000), Note),
            // Typing after a drag, then an agent's write, which leaves no
            // step of its own: the typing goes back, not the drag.
            (Some(9000), None, Some(1000), Note),
            // No steps left, an old drag, a newer forgotten step.
            (None, Some(2000), Some(1000), Nothing),
            (Some(500), Some(2000), Some(1000), Note),
            // A drag newer than whatever was forgotten still goes back.
            (None, Some(2000), Some(3000), Vault),
            (Some(1000), Some(2000), Some(3000), Vault),
            (Some(2000), Some(1000), None, Note),
            (None, Some(1000), None, Nothing),
        ] {
            assert_eq!(
                undo_target(buffer, forgotten, vault),
                expected,
                "note {buffer:?}, forgotten {forgotten:?}, drag {vault:?}"
            );
        }
    }
}
