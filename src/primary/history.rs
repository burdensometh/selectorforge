use super::{Key, Prepared, Version};
use crate::{Error, Result, Sequence};
use std::collections::{BTreeMap, btree_map};
use std::ops::Bound;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Primary {
    versions: BTreeMap<Key, Vec<Version>>,
    event_count: usize,
}

impl Primary {
    pub fn at(&self, key: &Key, seq: Sequence) -> Option<&Version> {
        let history = self.versions.get(key)?;
        let position = history.partition_point(|version| version.seq <= seq);
        position.checked_sub(1).map(|index| &history[index])
    }

    pub fn history(&self, key: &Key) -> &[Version] {
        self.versions.get(key).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn histories(&self) -> impl Iterator<Item = (&Key, &[Version])> {
        self.versions.iter().map(|(key, versions)| (key, versions.as_slice()))
    }

    pub fn versions(&self) -> impl Iterator<Item = (&Key, &Version)> {
        self.versions.iter().flat_map(|(key, versions)| {
            versions.iter().map(move |version| (key, version))
        })
    }

    pub fn event_count(&self) -> usize {
        self.event_count
    }

    pub fn known_keys(&self) -> usize {
        self.versions.len()
    }

    pub(crate) fn range(&self, minimum: Bound<Key>) -> btree_map::Range<'_, Key, Vec<Version>> {
        self.versions.range((minimum, Bound::Unbounded))
    }

    pub(crate) fn at_in(history: &[Version], seq: Sequence) -> Option<&Version> {
        let position = history.partition_point(|version| version.seq <= seq);
        position.checked_sub(1).map(|index| &history[index])
    }

    pub fn insert(&mut self, key: Key, version: Version) -> Result<()> {
        if version.seq == 0 {
            return Err(Error::Corrupt("row version zero is reserved".into()));
        }
        if version.row.as_ref().is_some_and(|row| row.key != key) {
            return Err(Error::Corrupt(format!("version carries a different row key for {key}")));
        }
        let versions = self.versions.entry(key.clone()).or_default();
        let position = versions.partition_point(|current| current.seq < version.seq);
        if versions.get(position).is_some_and(|current| current.seq == version.seq) {
            return Err(Error::Corrupt(format!("duplicate row event for {key} at {}", version.seq)));
        }
        versions.insert(position, version);
        self.event_count += 1;
        Ok(())
    }

    pub(crate) fn apply(&mut self, batch: &Prepared) -> Result<()> {
        for change in &batch.changes {
            self.insert(
                change.key.clone(),
                Version { seq: batch.seq, row: change.after.clone() },
            )?;
        }
        Ok(())
    }

    pub fn window(&self, after: Sequence, through: Sequence) -> impl Iterator<Item = (&Key, &Version)> {
        self.versions.iter().flat_map(move |(key, history)| {
            let start = history.partition_point(|version| version.seq <= after);
            let stop = history.partition_point(|version| version.seq <= through);
            history[start.min(stop)..stop].iter().map(move |version| (key, version))
        })
    }

    pub fn by_sequence(&self) -> BTreeMap<Sequence, Vec<(&Key, &Version)>> {
        let mut by_sequence: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (key, version) in self.versions() {
            by_sequence.entry(version.seq).or_default().push((key, version));
        }
        by_sequence
    }

    /// Compresses a full history to everything a reader with `boundary` as its
    /// oldest visible sequence still needs:
    ///
    /// - every version newer than `boundary`, and
    /// - for each key, the single version in effect at `boundary` (the newest
    ///   version at or below it), including a tombstone.
    ///
    /// Effective lookups and future predicates for any sequence at or above
    /// `boundary` keep their exact previous state, so conditional writes such as
    /// `@SEQ` still resolve across the retained boundary.
    pub(crate) fn retain(&self, boundary: Sequence) -> Self {
        let mut kept = Self::default();
        for (key, history) in self.histories() {
            let base = history.partition_point(|version| version.seq <= boundary);
            if let Some(version) = base.checked_sub(1).map(|index| &history[index]) {
                kept.insert(key.clone(), version.clone())
                    .expect("retained baseline has a unique sequence");
            }
            for version in &history[base..] {
                kept.insert(key.clone(), version.clone())
                    .expect("retained suffix preserves distinct sequences");
            }
        }
        kept
    }
}
