use crate::journal::{CommitReceipt, Transaction};
use crate::primary::{Batch, Check, Operation, Prepared, Primary};
use crate::{Error, Result, Sequence};

/// Describes a completed (or already-recorded) revert of one earlier commit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RevertOutcome {
    /// The commit that was undone.
    pub target: Sequence,
    /// The sequence of the compensating commit that undoes `target`.
    pub sequence: Sequence,
    pub receipt: CommitReceipt,
    pub changes: usize,
    /// True when the target had already been reverted, so no new commit was
    /// written and the existing revert receipt was returned.
    pub already: bool,
}

/// Builds the compensating row changes for reverting `target`.
///
/// Every key named by the original commit is restored to the version it held
/// immediately before that commit, guarded by an `At(target)` precondition.
/// If any one of those keys has since been rewritten the whole batch fails
/// with a conflict and nothing is committed, leaving every row untouched.
/// Keys the original commit never named are not part of the batch at all, so
/// they can keep being written independently.
pub(super) fn prepare(primary: &Primary, target: &Transaction, head: Sequence) -> Result<Prepared> {
    let target_seq = target.sequence();
    if target_seq > head {
        return Err(Error::Unavailable(format!(
            "commit {target_seq} is above the captured head {head}"
        )));
    }
    let mut batch = Batch::default();
    for change in &target.rows.changes {
        let restored = primary.at(&change.key, target_seq - 1).and_then(|version| version.row.clone());
        let operation = match restored {
            Some(row) => Operation::Put { row, check: Check::At(target_seq) },
            None => Operation::Delete { key: change.key.clone(), check: Check::At(target_seq) },
        };
        batch.add(operation)?;
    }
    batch.prepare(primary, head).map_err(|error| match error {
        Error::Conflict(message) => {
            Error::Conflict(format!("cannot revert commit {target_seq}: {message}"))
        }
        other => other,
    })
}
