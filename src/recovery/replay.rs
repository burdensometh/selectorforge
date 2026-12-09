use crate::journal::{Archive, CommitReceipt, Journal, Transaction};
use crate::posting::{self, Event, Index};
use crate::primary::{Primary, Version};
use crate::segment::{Layout, Manifest, Side};
use crate::{Error, Result, Sequence};
use std::collections::BTreeMap;

#[derive(Debug)]
pub(super) struct Recovered {
    pub(super) primary: Primary,
    pub(super) index: Index,
    pub(super) manifest: Manifest,
    pub(super) archive: Archive,
}

impl Recovered {
    /// Oldest sequence this view may still serve. Sequences below this have been
    /// summarised away by retention and can no longer be reconstructed exactly.
    pub(super) fn retained(&self) -> Sequence {
        self.manifest.retained()
    }
}

pub(super) fn load(layout: &Layout, journal: &Journal) -> Result<Recovered> {
    let mut loaded = layout.load()?;
    let retained = loaded.manifest.retained();
    let row_coverage = loaded.manifest.through(Side::Rows);
    let index_coverage = loaded.manifest.through(Side::Postings);
    let mut reconciliation = Reconciliation::new(&loaded.index, retained, row_coverage, index_coverage);
    let mut redo = Primary::default();
    let archive = journal.replay(|transaction, receipt| {
        let head = receipt.sequence - 1;
        transaction.verify(&redo, head)?;
        if receipt.sequence > retained {
            reconciliation.rows(&loaded.primary, &transaction)?;
            reconciliation.postings(&transaction, receipt)?;
        }
        if receipt.sequence > row_coverage {
            loaded.primary.apply(&transaction.rows)?;
        }
        redo.apply(&transaction.rows)
    })?;

    if row_coverage > archive.commits || index_coverage > archive.commits {
        return Err(Error::Corrupt(format!(
            "manifest coverage {row_coverage}/{index_coverage} exceeds confirmed WAL {}",
            archive.commits
        )));
    }
    if retained > archive.commits {
        return Err(Error::Corrupt(format!(
            "retention boundary {retained} exceeds confirmed WAL {}",
            archive.commits
        )));
    }
    let replay_postings = reconciliation.finish()?;
    let expected = redo.retain(retained);
    if loaded.primary != expected {
        return Err(Error::Corrupt("materialized row history differs from sealed WAL".into()));
    }
    loaded.index.add_replay(replay_postings)?;
    let audit = posting::audit(&loaded.primary, &loaded.index, archive.commits, 1);
    if !audit.consistent() {
        return Err(Error::Corrupt(format!(
            "posting history disagrees with primary at {}: {:?}",
            archive.commits,
            audit.examples.first()
        )));
    }
    Ok(Recovered {
        primary: loaded.primary,
        index: loaded.index,
        manifest: loaded.manifest,
        archive,
    })
}

struct Reconciliation<'a> {
    retained: Sequence,
    row_coverage: Sequence,
    index_coverage: Sequence,
    physical_postings: BTreeMap<Sequence, Vec<&'a Event>>,
    new_postings: Vec<Event>,
}

impl<'a> Reconciliation<'a> {
    fn new(
        index: &'a Index,
        retained: Sequence,
        row_coverage: Sequence,
        index_coverage: Sequence,
    ) -> Self {
        let mut physical_postings = BTreeMap::<_, Vec<_>>::new();
        for event in index.events().filter(|event| event.seq > retained) {
            physical_postings.entry(event.seq).or_default().push(event);
        }
        Self { retained, row_coverage, index_coverage, physical_postings, new_postings: Vec::new() }
    }

    fn rows(&self, primary: &Primary, transaction: &Transaction) -> Result<()> {
        let seq = transaction.sequence();
        if seq > self.retained && seq <= self.row_coverage {
            for change in &transaction.rows.changes {
                let current = primary.at(&change.key, seq);
                if !current.is_some_and(|version: &Version| version.seq == seq && version.row == change.after) {
                    return Err(Error::Corrupt(format!(
                        "row segment missing or disagrees with {} at sealed sequence {seq}",
                        change.key
                    )));
                }
            }
        }
        Ok(())
    }

    fn postings(&mut self, transaction: &Transaction, receipt: CommitReceipt) -> Result<()> {
        if receipt.sequence <= self.index_coverage {
            let materialized = self.physical_postings.remove(&receipt.sequence).unwrap_or_default();
            if !materialized.into_iter().eq(transaction.postings.iter()) {
                return Err(Error::Corrupt(format!(
                    "posting segment differs from sealed transaction {}",
                    receipt.sequence
                )));
            }
        } else {
            self.new_postings.extend(transaction.postings.iter().cloned());
        }
        Ok(())
    }

    fn finish(self) -> Result<Vec<Event>> {
        if let Some((&seq, _)) = self.physical_postings.first_key_value() {
            return Err(Error::Corrupt(format!("posting segment contains an unbound event at {seq}")));
        }
        Ok(self.new_postings)
    }
}
