use super::Query;
use crate::primary::check_page_size;
use crate::recovery::ReadView;
use crate::{Error, Result, Sequence};
use std::ops::RangeInclusive;

const MAX_WINDOWS: usize = 32;

#[derive(Clone, Debug)]
pub struct SelectionPoint {
    pub sequence: Sequence,
    pub exact_matches: usize,
    pub verified_candidates: usize,
    pub discarded_candidates: usize,
}

#[derive(Debug)]
pub struct SelectionSamples {
    pub captured_head: Sequence,
    pub points: Vec<SelectionPoint>,
}

impl Query {
    pub fn samples(
        &self,
        view: &ReadView,
        sequences: RangeInclusive<Sequence>,
        limit: usize,
    ) -> Result<SelectionSamples> {
        check_page_size(limit)?;
        if limit > MAX_WINDOWS {
            return Err(Error::Limit(format!("sample limit is {MAX_WINDOWS}")));
        }
        let captured_head = view.status().head;
        let first = *sequences.start();
        let last = *sequences.end();
        if last < first {
            return Err(Error::Input("sample range is reversed".into()));
        }
        if last > captured_head {
            return Err(Error::Unavailable(format!("sample range exceeds captured head {captured_head}")));
        }
        let distance = last - first;
        if distance >= limit as u64 {
            return Err(Error::Limit("sample range exceeds the requested number of snapshots".into()));
        }
        let mut points = Vec::with_capacity(distance as usize + 1);
        for sequence in sequences {
            let sample = view.at(sequence)?;
            let count = self.count(&sample)?;
            points.push(SelectionPoint {
                sequence,
                exact_matches: count.stats.matches,
                verified_candidates: count.stats.checked_rows,
                discarded_candidates: count.stats.false_positives,
            });
        }
        Ok(SelectionSamples { captured_head, points })
    }
}
