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

pub(super) fn load(layout: &Layout, journal: &Journal) -> Result<Recovered> {
    let mut loaded = layout.load()?;
    let row_coverage = loaded.manifest.through(Side::Rows);
    let index_coverage = loaded.manifest.through(Side::Postings);
    let index_healthy = loaded.postings_fault.is_none();

    // With a healthy posting stream every sealed transaction is cross-checked
    // against the materialized postings. When the posting stream is damaged we
    // still recover every row from the primary history and sealed WAL; the
    // index is then marked unavailable until it is rebuilt from those rows.
    let mut reconciliation = index_healthy
        .then(|| Reconciliation::new(&loaded.index, row_coverage, index_coverage));
    let mut redo = Primary::default();
    let archive = journal.replay(|transaction, receipt| {
        let head = receipt.sequence - 1;
        transaction.verify(&redo, head)?;
        if let Some(reconciliation) = reconciliation.as_mut() {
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
    if loaded.primary != redo {
        return Err(Error::Corrupt("materialized row history differs from sealed WAL".into()));
    }

    let index = match (index_healthy, reconciliation) {
        (true, Some(reconciliation)) => {
            let replay_postings = reconciliation.finish()?;
            loaded.index.add_replay(replay_postings)?;
            let audit = posting::audit(&loaded.primary, &loaded.index, archive.commits, 1);
            if !audit.consistent() {
                return Err(Error::Corrupt(format!(
                    "posting history disagrees with primary at {}: {:?}",
                    archive.commits,
                    audit.examples.first()
                )));
            }
            loaded.index
        }
        _ => {
            let reason = loaded.postings_fault.unwrap_or_else(|| "posting stream unavailable".to_owned());
            Index::unavailable(reason)
        }
    };

    Ok(Recovered {
        primary: loaded.primary,
        index,
        manifest: loaded.manifest,
        archive,
    })
}

struct Reconciliation<'a> {
    row_coverage: Sequence,
    index_coverage: Sequence,
    physical_postings: BTreeMap<Sequence, Vec<&'a Event>>,
    new_postings: Vec<Event>,
}

impl<'a> Reconciliation<'a> {
    fn new(index: &'a Index, row_coverage: Sequence, index_coverage: Sequence) -> Self {
        let mut physical_postings = BTreeMap::<_, Vec<_>>::new();
        for event in index.events() {
            physical_postings.entry(event.seq).or_default().push(event);
        }
        Self { row_coverage, index_coverage, physical_postings, new_postings: Vec::new() }
    }

    fn rows(&self, primary: &Primary, transaction: &Transaction) -> Result<()> {
        let seq = transaction.sequence();
        if seq <= self.row_coverage {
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
