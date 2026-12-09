use super::binary::{Decoder, Encoder};
use super::{frame, records};
use crate::posting::{Event, derive};
use crate::primary::{Change, MAX_BATCH, MAX_FIELDS, MAX_TERMS, Prepared, Primary};
use crate::{Error, Result, Sequence};

const BODY_FORMAT: u8 = 2;
const LEGACY_BODY_FORMAT: u8 = 1;
const MAX_POSTINGS: usize = MAX_BATCH * MAX_TERMS * 2;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Transaction {
    pub rows: Prepared,
    pub postings: Vec<Event>,
}

impl Transaction {
    pub fn new(primary: &Primary, rows: Prepared, head: Sequence) -> Result<Self> {
        rows.verify(primary, head)?;
        let postings = derive(primary, &rows);
        Ok(Self { rows, postings })
    }

    pub fn sequence(&self) -> Sequence {
        self.rows.seq
    }

    pub fn verify(&self, primary: &Primary, head: Sequence) -> Result<()> {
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
        encoder.u8(BODY_FORMAT);
        encoder.u64(self.sequence());
        encoder.sized(self.rows.changes.len())?;
        for change in &self.rows.changes {
            records::key(&mut encoder, &change.key)?;
            records::check(&mut encoder, change.check);
            encoder.u64(change.before.unwrap_or(0));
            records::row(&mut encoder, change.after.as_ref())?;
            encoder.u64(change.baseline.unwrap_or(0));
            match &change.patch {
                Some(fields) => {
                    encoder.u8(1);
                    records::fields(&mut encoder, fields)?;
                }
                None => encoder.u8(0),
            }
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
        if format != BODY_FORMAT && format != LEGACY_BODY_FORMAT {
            return Err(Error::Corrupt("unsupported transaction encoding".into()));
        }
        let seq = decoder.u64()?;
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
            let (baseline, patch) = if format == LEGACY_BODY_FORMAT {
                (before, None)
            } else {
                let baseline = match decoder.u64()? {
                    0 => None,
                    prior if prior < seq => Some(prior),
                    _ => return Err(Error::Corrupt("invalid patch baseline".into())),
                };
                let patch = match decoder.u8()? {
                    0 => None,
                    1 => Some(records::read_fields(&mut decoder, MAX_FIELDS * MAX_TERMS)?),
                    _ => return Err(Error::Corrupt("invalid patch marker".into())),
                };
                if patch.is_some() && after.is_none() {
                    return Err(Error::Corrupt("patch without a resulting row".into()));
                }
                (baseline, patch)
            };
            changes.push(Change { key, check, before, baseline, after, patch });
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
        Ok(Self { rows: Prepared { seq, changes }, postings })
    }
}

fn check_frame_capacity(encoder: &Encoder) -> Result<()> {
    if encoder.len() > frame::MAX_FRAME as usize {
        return Err(Error::Limit("encoded transaction exceeds WAL frame limit".into()));
    }
    Ok(())
}
