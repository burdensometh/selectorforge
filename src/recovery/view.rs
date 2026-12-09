use super::replay::Recovered;
use crate::journal::{Archive, Tail};
use crate::posting::{self, Audit, Index};
use crate::primary::{Key, KeyWindow, Primary, PrimaryPage, Version};
use crate::segment::{Manifest, Side};
use crate::{Error, Result, Sequence};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Status {
    pub head: Sequence,
    pub row_watermark: Sequence,
    pub posting_watermark: Sequence,
    pub manifest_generation: u64,
    pub segment_pairs: usize,
    pub row_events: usize,
    pub posting_events: usize,
    pub known_keys: usize,
    pub wal_bytes: u64,
    pub wal_confirmed_bytes: u64,
    pub tail: Tail,
    pub index_available: bool,
}

impl Status {
    fn from_state(state: &Recovered) -> Self {
        Self {
            head: state.archive.commits,
            row_watermark: state.manifest.through(Side::Rows),
            // While the derived index is unavailable it can answer nothing, so
            // it must not advertise a watermark that implies queryable postings.
            posting_watermark: if state.index.is_available() {
                state.manifest.through(Side::Postings)
            } else {
                0
            },
            manifest_generation: state.manifest.generation(),
            segment_pairs: state.manifest.runs().len(),
            row_events: state.primary.event_count(),
            posting_events: state.index.event_count(),
            known_keys: state.primary.known_keys(),
            wal_bytes: state.archive.size,
            wal_confirmed_bytes: state.archive.valid_bytes,
            tail: state.archive.tail,
            index_available: state.index.is_available(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ReadView {
    seq: Sequence,
    state: Arc<Recovered>,
}

impl ReadView {
    pub(super) fn new(state: Recovered) -> Self {
        Self { seq: state.archive.commits, state: Arc::new(state) }
    }

    pub fn at(&self, seq: Sequence) -> Result<Self> {
        if seq > self.state.archive.commits {
            return Err(Error::Unavailable(format!(
                "snapshot {seq} is above captured head {}",
                self.state.archive.commits
            )));
        }
        Ok(Self { seq, state: Arc::clone(&self.state) })
    }

    pub fn sequence(&self) -> Sequence {
        self.seq
    }

    pub fn status(&self) -> Status {
        Status::from_state(&self.state)
    }

    pub fn archive(&self) -> Archive {
        self.state.archive
    }

    pub fn manifest(&self) -> &Manifest {
        &self.state.manifest
    }

    pub fn primary(&self) -> &Primary {
        &self.state.primary
    }

    pub fn index(&self) -> &Index {
        &self.state.index
    }

    pub fn index_available(&self) -> bool {
        self.state.index.is_available()
    }

    pub fn index_fault(&self) -> Option<&str> {
        self.state.index.fault()
    }

    pub fn get(&self, key: &Key) -> Option<&Version> {
        self.state.primary.at(key, self.seq)
    }

    pub fn history(&self, key: &Key) -> &[Version] {
        let history = self.state.primary.history(key);
        let end = history.partition_point(|version| version.seq <= self.seq);
        &history[..end]
    }

    pub fn history_before(&self, key: &Key, exclusive: Sequence) -> &[Version] {
        let visible = self.history(key);
        let end = visible.partition_point(|version| version.seq < exclusive);
        &visible[..end]
    }

    pub fn rows(&self, window: &KeyWindow, limit: usize) -> Result<PrimaryPage<'_>> {
        self.state.primary.page(window, self.seq, limit)
    }

    pub fn audit(&self, max_examples: usize) -> Audit {
        posting::audit(&self.state.primary, &self.state.index, self.seq, max_examples)
    }

    pub fn audit_checked(&self, max_examples: usize) -> Result<Audit> {
        if let Some(reason) = self.state.index.fault() {
            return Err(Error::Unavailable(format!(
                "cannot verify attribute index: {reason}; rebuild the index"
            )));
        }
        Ok(self.audit(max_examples))
    }
}
