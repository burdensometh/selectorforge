use super::{Fields, Key, MAX_BATCH, Primary, Row, Version};
use crate::{Error, Result, Sequence};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Check {
    Any,
    Missing,
    At(Sequence),
}

impl Check {
    fn require(self, key: &Key, previous: Option<&Version>) -> Result<()> {
        let allowed = match self {
            Self::Any => true,
            Self::Missing => previous.is_none_or(|version| !version.present()),
            Self::At(seq) => previous.is_some_and(|version| version.seq == seq),
        };
        if allowed {
            return Ok(());
        }
        let found = previous.map_or_else(
            || "never written".to_owned(),
            |version| {
                if version.present() {
                    format!("at {}", version.seq)
                } else {
                    format!("deleted at {}", version.seq)
                }
            },
        );
        Err(Error::Conflict(format!("{key} precondition {self:?} failed ({found})")))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Operation {
    /// Replaces the entire row (attributes and body).
    Put { row: Row, check: Check },
    /// Replaces only the named attributes, retaining the latest value of
    /// every other attribute and the latest body.
    ///
    /// `check` selects the baseline version whose per-attribute history
    /// gates the patch. `At(seq)` names a historical baseline rather than
    /// requiring the current version to equal `seq`.
    Patch { key: Key, fields: Fields, check: Check },
    Delete { key: Key, check: Check },
}

impl Operation {
    pub fn key(&self) -> &Key {
        match self {
            Self::Put { row, .. } => &row.key,
            Self::Patch { key, .. } | Self::Delete { key, .. } => key,
        }
    }

    pub fn check(&self) -> Check {
        match self {
            Self::Put { check, .. } | Self::Patch { check, .. } | Self::Delete { check, .. } => *check,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Batch {
    operations: BTreeMap<Key, Operation>,
}

impl Batch {
    pub fn add(&mut self, operation: Operation) -> Result<()> {
        let key = operation.key();
        if self.operations.contains_key(key) {
            return Err(Error::Input(format!("duplicate batch key {key}")));
        }
        if self.operations.len() == MAX_BATCH {
            return Err(Error::Limit(format!("batch exceeds {MAX_BATCH} operations")));
        }
        if let Operation::Put { row, .. } = &operation {
            row.validate()?;
        }
        if let Operation::Patch { fields, .. } = &operation {
            if fields.is_empty() {
                return Err(Error::Input("patch requires at least one attribute".into()));
            }
            fields.within_limits()?;
        }
        self.operations.insert(key.clone(), operation);
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.operations.len()
    }

    pub fn is_empty(&self) -> bool {
        self.operations.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Operation> {
        self.operations.values()
    }

    pub fn prepare(&self, state: &Primary, head: Sequence) -> Result<Prepared> {
        if self.is_empty() {
            return Err(Error::Input("empty transaction".into()));
        }
        let seq = head.checked_add(1).ok_or_else(|| Error::Limit("sequence exhausted".into()))?;
        let mut changes = Vec::with_capacity(self.len());
        for operation in self.iter() {
            let key = operation.key();
            let previous = state.at(key, head);
            match operation {
                Operation::Patch { fields, check, .. } => {
                    changes.push(patch_change(state, key, fields, *check, head)?);
                }
                Operation::Put { row, .. } => {
                    operation.check().require(key, previous)?;
                    changes.push(Change {
                        key: key.clone(),
                        check: operation.check(),
                        before: previous.map(|version| version.seq),
                        baseline: previous.map(|version| version.seq),
                        after: Some(row.clone()),
                        patch: None,
                    });
                }
                Operation::Delete { .. } => {
                    operation.check().require(key, previous)?;
                    changes.push(Change {
                        key: key.clone(),
                        check: operation.check(),
                        before: previous.map(|version| version.seq),
                        baseline: previous.map(|version| version.seq),
                        after: None,
                        patch: None,
                    });
                }
            }
        }
        Ok(Prepared { seq, changes })
    }
}

/// Builds the final row for one patch.
///
/// `check` chooses the baseline version: `At(seq)` names the row visible at
/// that sequence, while `Any` uses the latest version. Every touched
/// attribute is then compared against its own history after the baseline, so
/// an intermediate change is rejected even when the value has since returned
/// to the baseline's value.
fn patch_change(
    state: &Primary,
    key: &Key,
    updates: &Fields,
    check: Check,
    head: Sequence,
) -> Result<Change> {
    let latest = state.at(key, head);
    let (baseline, since) = match check {
        Check::At(at) => {
            if at == 0 {
                return Err(Error::Input("patch baseline must be positive".into()));
            }
            if at > head {
                return Err(Error::Conflict(format!(
                    "{key} patch baseline @{at} is above the current head {head}"
                )));
            }
            let baseline = state.at(key, at);
            let since = baseline.map_or(at, |version| version.seq);
            (baseline, since)
        }
        Check::Any => {
            let since = latest.map_or(head, |version| version.seq);
            (latest, since)
        }
        Check::Missing => {
            return Err(Error::Input("patch cannot require a missing row".into()));
        }
    };
    let base = baseline.and_then(|version| version.row.as_ref());
    let latest_row = latest.and_then(|version| version.row.as_ref());

    if matches!(check, Check::At(_)) && base.is_none() {
        return Err(Error::Conflict(format!(
            "{key} has no present row at the patch baseline"
        )));
    }
    let Some(latest_row) = latest_row else {
        return Err(Error::Conflict(format!("{key} has no current row to patch")));
    };

    for (field, _) in updates.iter() {
        let base_values = base.and_then(|row| row.fields.get(field));
        let touched = state
            .history(key)
            .iter()
            .filter(|version| version.seq > since && version.seq <= head)
            .find(|version| attribute(version.row.as_ref(), field) != base_values);
        if let Some(version) = touched {
            return Err(Error::Conflict(format!(
                "{key} attribute {field:?} changed after the patch baseline (at {})",
                version.seq
            )));
        }
    }

    let after = {
        Row::new(key.clone(), latest_row.fields.replaced(updates), latest_row.body.clone())
            .map_err(|error| error.stored("patched row"))?
    };
    Ok(Change {
        key: key.clone(),
        check,
        before: latest.map(|version| version.seq),
        baseline: baseline.map(|version| version.seq),
        after: Some(after),
        patch: Some(updates.clone()),
    })
}

fn attribute<'a>(row: Option<&'a Row>, field: &str) -> Option<&'a std::collections::BTreeSet<String>> {
    row.and_then(|row| row.fields.get(field))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Change {
    pub key: Key,
    pub check: Check,
    /// Latest version visible at the commit head, if any.
    pub before: Option<Sequence>,
    /// Version whose attribute values the patch actually built on, if any.
    pub baseline: Option<Sequence>,
    pub after: Option<Row>,
    /// Attributes replaced by a patch, `None` for a whole-row write.
    pub patch: Option<Fields>,
}

impl Change {
    pub fn operation(&self) -> Operation {
        match (&self.patch, &self.after) {
            (Some(fields), _) => {
                Operation::Patch { key: self.key.clone(), fields: fields.clone(), check: self.check }
            }
            (None, Some(row)) => Operation::Put { row: row.clone(), check: self.check },
            (None, None) => Operation::Delete { key: self.key.clone(), check: self.check },
        }
    }
}


#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Prepared {
    pub seq: Sequence,
    pub changes: Vec<Change>,
}

impl Prepared {
    pub fn into_batch(&self) -> Result<Batch> {
        let mut batch = Batch::default();
        for change in &self.changes {
            if change.after.as_ref().is_some_and(|row| row.key != change.key) {
                return Err(Error::Corrupt("transaction row key differs from change key".into()));
            }
            batch.add(change.operation())?;
        }
        Ok(batch)
    }

    pub fn verify(&self, state: &Primary, head: Sequence) -> Result<()> {
        let reconstructed = self
            .into_batch()
            .and_then(|batch| batch.prepare(state, head))
            .map_err(|failure| Error::Corrupt(format!("transaction {}: {failure}", self.seq)))?;
        if &reconstructed != self {
            return Err(Error::Corrupt(format!(
                "transaction {} disagrees with the actual previous rows",
                self.seq
            )));
        }
        Ok(())
    }
}
