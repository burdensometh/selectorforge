use crate::journal::binary::{Decoder, Encoder};
use crate::{Error, Result, Sequence};
use std::fmt;

const FORMAT: u8 = 2;
const LEGACY_FORMAT: u8 = 1;
pub const MAX_RUNS: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Side {
    Rows,
    Postings,
}

impl Side {
    pub fn label(self) -> &'static str {
        match self {
            Self::Rows => "rows",
            Self::Postings => "postings",
        }
    }

    pub(crate) fn number(self) -> u8 {
        match self {
            Self::Rows => 1,
            Self::Postings => 2,
        }
    }

    pub(crate) fn from_number(number: u8) -> Result<Self> {
        match number {
            1 => Ok(Self::Rows),
            2 => Ok(Self::Postings),
            _ => Err(Error::Corrupt("unknown segment side".into())),
        }
    }
}

impl fmt::Display for Side {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(output, "{}", self.label())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Coverage {
    pub after: Sequence,
    pub through: Sequence,
}

impl Coverage {
    pub fn checked(after: Sequence, through: Sequence) -> Result<Self> {
        if through <= after {
            return Err(Error::Corrupt(format!("empty segment interval ({after}, {through}]")));
        }
        Ok(Self { after, through })
    }

    pub fn contains(&self, seq: Sequence) -> bool {
        self.after < seq && seq <= self.through
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunInfo {
    pub coverage: Coverage,
    pub records: u64,
    pub digest: u32,
    pub bytes: u64,
}

impl RunInfo {
    fn encode(self, encoder: &mut Encoder) {
        encoder.u64(self.coverage.after);
        encoder.u64(self.coverage.through);
        encoder.u64(self.records);
        encoder.u32(self.digest);
        encoder.u64(self.bytes);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        let after = decoder.u64()?;
        let through = decoder.u64()?;
        Ok(Self {
            coverage: Coverage::checked(after, through)?,
            records: decoder.u64()?,
            digest: decoder.u32()?,
            bytes: decoder.u64()?,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Pair {
    pub generation: u64,
    pub rows: RunInfo,
    pub postings: RunInfo,
}

impl Pair {
    pub fn run(self, side: Side) -> RunInfo {
        match side {
            Side::Rows => self.rows,
            Side::Postings => self.postings,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Manifest {
    generation: u64,
    retained: Sequence,
    runs: Vec<Pair>,
}

impl Manifest {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Oldest sequence that a reopened database still serves. Sequences below
    /// this boundary have been discarded from the sorted row and posting files.
    pub fn retained(&self) -> Sequence {
        self.retained
    }

    pub fn runs(&self) -> &[Pair] {
        &self.runs
    }

    pub fn through(&self, side: Side) -> Sequence {
        self.runs.last().map_or(0, |pair| pair.run(side).coverage.through)
    }

    pub fn next_generation(&self) -> Result<u64> {
        self.generation.checked_add(1).ok_or_else(|| Error::Limit("manifest generation exhausted".into()))
    }

    pub(crate) fn extended(&self, pair: Pair) -> Result<Self> {
        if self.runs.len() == MAX_RUNS {
            return Err(Error::Limit("too many runs, compact existing runs first".into()));
        }
        let mut runs = self.runs.clone();
        runs.push(pair);
        let manifest = Self { generation: pair.generation, retained: self.retained, runs };
        manifest.validate()?;
        Ok(manifest)
    }

    pub(crate) fn replaced(&self, pair: Pair) -> Result<Self> {
        let manifest = Self { generation: pair.generation, retained: self.retained, runs: vec![pair] };
        manifest.validate()?;
        Ok(manifest)
    }

    /// Builds a manifest whose single pair holds only the retained history.
    pub(crate) fn retained_pair(pair: Pair, retained: Sequence) -> Result<Self> {
        let manifest = Self { generation: pair.generation, retained, runs: vec![pair] };
        manifest.validate()?;
        Ok(manifest)
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let mut encoder = Encoder::default();
        encoder.u8(FORMAT);
        encoder.u64(self.generation);
        encoder.u64(self.retained);
        encoder.sized(self.runs.len())?;
        for run in &self.runs {
            encoder.u64(run.generation);
            run.rows.encode(&mut encoder);
            run.postings.encode(&mut encoder);
        }
        Ok(encoder.finish())
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let mut decoder = Decoder::new(bytes);
        let format = decoder.u8()?;
        if format != FORMAT && format != LEGACY_FORMAT {
            return Err(Error::Corrupt("unsupported manifest version".into()));
        }
        let generation = decoder.u64()?;
        let retained = if format >= 2 { decoder.u64()? } else { 0 };
        let count = decoder.sized(MAX_RUNS)?;
        let mut runs = Vec::with_capacity(count);
        for _ in 0..count {
            runs.push(Pair {
                generation: decoder.u64()?,
                rows: RunInfo::decode(&mut decoder)?,
                postings: RunInfo::decode(&mut decoder)?,
            });
        }
        decoder.finish()?;
        let manifest = Self { generation, retained, runs };
        manifest.validate()?;
        Ok(manifest)
    }

    fn validate(&self) -> Result<()> {
        let mut last = 0;
        let mut rows_through = 0;
        let mut postings_through = 0;
        for pair in &self.runs {
            if pair.generation <= last {
                return Err(Error::Corrupt("manifest generations are not increasing".into()));
            }
            last = pair.generation;
            for (side, previous) in [(Side::Rows, &mut rows_through), (Side::Postings, &mut postings_through)] {
                let run = pair.run(side);
                if run.coverage.after != *previous || run.coverage.through <= *previous {
                    return Err(Error::Corrupt(format!(
                        "{side} coverage has a hole or overlap after {}",
                        *previous
                    )));
                }
                if run.bytes < 32 || run.records > run.bytes / 16 {
                    return Err(Error::Corrupt(format!("invalid {side} count or byte size")));
                }
                *previous = run.coverage.through;
            }
        }
        if last != self.generation {
            return Err(Error::Corrupt("manifest generation differs from its last pair".into()));
        }
        if self.runs.is_empty() {
            if self.retained != 0 {
                return Err(Error::Corrupt("retention boundary without any segment runs".into()));
            }
        } else if self.retained > rows_through || self.retained > postings_through {
            return Err(Error::Corrupt(format!(
                "retention boundary {} is above segment coverage {rows_through}/{postings_through}",
                self.retained
            )));
        }
        Ok(())
    }
}
