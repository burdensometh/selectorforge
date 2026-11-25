use super::{Key, MAX_BATCH, Primary, Row, Version};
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
    Put { row: Row, check: Check },
    Delete { key: Key, check: Check },
}

impl Operation {
    pub fn key(&self) -> &Key {
        match self {
            Self::Put { row, .. } => &row.key,
            Self::Delete { key, .. } => key,
        }
    }

    pub fn check(&self) -> Check {
        match self {
            Self::Put { check, .. } | Self::Delete { check, .. } => *check,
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
            operation.check().require(key, previous)?;
            let after = match operation {
                Operation::Put { row, .. } => Some(row.clone()),
                Operation::Delete { .. } => None,
            };
            changes.push(Change {
                key: key.clone(),
                check: operation.check(),
                before: previous.map(|version| version.seq),
                after,
            });
        }
        Ok(Prepared { seq, changes })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Change {
    pub key: Key,
    pub check: Check,
    pub before: Option<Sequence>,
    pub after: Option<Row>,
}

impl Change {
    pub fn operation(&self) -> Operation {
        match &self.after {
            Some(row) => Operation::Put { row: row.clone(), check: self.check },
            None => Operation::Delete { key: self.key.clone(), check: self.check },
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
