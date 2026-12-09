use super::binary::{Decoder, Encoder};
use super::{frame, records};
use crate::posting::{Event, derive};
use crate::primary::{Change, MAX_BATCH, MAX_TERMS, Prepared, Primary};
use crate::{Error, Result, Sequence};

const BODY_FORMAT: u8 = 1;
const REVERT_FORMAT: u8 = 2;
const MAX_POSTINGS: usize = MAX_BATCH * MAX_TERMS * 2;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Transaction {
    pub rows: Prepared,
    pub postings: Vec<Event>,
    /// Set when this transaction is a compensating revert of an earlier commit.
    /// The value is the sequence of the commit it undoes.
    pub reverts: Option<Sequence>,
}

impl Transaction {
    pub fn new(primary: &Primary, rows: Prepared, head: Sequence) -> Result<Self> {
        rows.verify(primary, head)?;
        let postings = derive(primary, &rows);
        Ok(Self { rows, postings, reverts: None })
    }

    /// Builds a compensating transaction that records which earlier commit it
    /// undoes. The revert relation lives in the sealed body, so it survives a
    /// lost client receipt and every later reopen.
    pub fn revert(primary: &Primary, rows: Prepared, head: Sequence, target: Sequence) -> Result<Self> {
        let mut transaction = Self::new(primary, rows, head)?;
        if target == 0 || target >= transaction.sequence() {
            return Err(Error::Input(format!(
                "revert target {target} must precede {}",
                transaction.sequence()
            )));
        }
        transaction.reverts = Some(target);
        Ok(transaction)
    }

    pub fn sequence(&self) -> Sequence {
        self.rows.seq
    }

    pub fn verify(&self, primary: &Primary, head: Sequence) -> Result<()> {
        if let Some(target) = self.reverts {
            if target == 0 || target >= self.sequence() {
                return Err(Error::Corrupt(format!(
                    "transaction {} reverts invalid sequence {target}",
                    self.sequence()
                )));
            }
        }
        self.rows.verify(primary, head)?;
        let derived = derive(primary, &self.rows);
        if derived != self.postings {
            return Err(Error::Corrupt(format!(
                "transaction {} posting delta disagrees with row before/after state",
                self.sequence()
            )));
        }
        Ok(())
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let mut encoder = Encoder::default();
        encoder.u8(if self.reverts.is_some() { REVERT_FORMAT } else { BODY_FORMAT });
        encoder.u64(self.sequence());
        if let Some(target) = self.reverts {
            encoder.u64(target);
        }
        encoder.sized(self.rows.changes.len())?;
        for change in &self.rows.changes {
            records::key(&mut encoder, &change.key)?;
            records::check(&mut encoder, change.check);
            encoder.u64(change.before.unwrap_or(0));
            records::row(&mut encoder, change.after.as_ref())?;
            check_frame_capacity(&encoder)?;
        }
        encoder.sized(self.postings.len())?;
        check_frame_capacity(&encoder)?;
        for posting in &self.postings {
            records::event(&mut encoder, posting)?;
            check_frame_capacity(&encoder)?;
        }
        Ok(encoder.finish())
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let mut decoder = Decoder::new(bytes);
        let format = decoder.u8()?;
        if format != BODY_FORMAT && format != REVERT_FORMAT {
            return Err(Error::Corrupt("unsupported transaction encoding".into()));
        }
        let seq = decoder.u64()?;
        let reverts = if format == REVERT_FORMAT {
            let target = decoder.u64()?;
            if target == 0 || target >= seq {
                return Err(Error::Corrupt("invalid revert target sequence".into()));
            }
            Some(target)
        } else {
            None
        };
        let count = decoder.sized(MAX_BATCH)?;
        if seq == 0 || count == 0 {
            return Err(Error::Corrupt("invalid empty or zero-sequence transaction".into()));
        }
        let mut changes = Vec::<Change>::with_capacity(count);
        for _ in 0..count {
            let key = records::read_key(&mut decoder)?;
            if changes.last().is_some_and(|last| last.key >= key) {
                return Err(Error::Corrupt("non-canonical transaction row order".into()));
            }
            let check = records::read_check(&mut decoder)?;
            let before = match decoder.u64()? {
                0 => None,
                prior if prior < seq => Some(prior),
                _ => return Err(Error::Corrupt("invalid transaction predecessor".into())),
            };
            let after = records::read_row(&mut decoder, &key)?;
            changes.push(Change { key, before, check, after });
        }

        let count = decoder.sized(MAX_POSTINGS)?;
        let mut postings = Vec::<Event>::with_capacity(count.min(bytes.len() / 24));
        for _ in 0..count {
            let event = records::read_event(&mut decoder)?;
            if event.seq != seq || postings.last().is_some_and(|last| last.coordinate() >= event.coordinate()) {
                return Err(Error::Corrupt("non-canonical transaction posting order or sequence".into()));
            }
            postings.push(event);
        }
        decoder.finish()?;
        Ok(Self { rows: Prepared { seq, changes }, postings, reverts })
    }
}

fn check_frame_capacity(encoder: &Encoder) -> Result<()> {
    if encoder.len() > frame::MAX_FRAME as usize {
        return Err(Error::Limit("encoded transaction exceeds WAL frame limit".into()));
    }
    Ok(())
}
