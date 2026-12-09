use super::{Action, Event, Term};
use crate::primary::Key;
use crate::{Error, Result, Sequence};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunSource {
    Segment(u64),
    Replay,
}

#[derive(Clone, Debug)]
pub struct Run {
    source: RunSource,
    events: Vec<Event>,
    terms: usize,
}

impl Run {
    pub fn new(source: RunSource, events: Vec<Event>) -> Result<Self> {
        let mut prior: Option<&Event> = None;
        let mut terms = 0;
        for event in &events {
            event.validate()?;
            if let Some(last) = prior {
                if last.coordinate() >= event.coordinate() {
                    return Err(Error::Corrupt(format!("out-of-order posting in {source:?}")));
                }
            }
            if prior.is_none_or(|last| last.term != event.term) {
                terms += 1;
            }
            prior = Some(event);
        }
        Ok(Self { source, events, terms })
    }

    pub fn source(&self) -> RunSource {
        self.source
    }

    pub fn events(&self) -> &[Event] {
        &self.events
    }

    pub fn term_count(&self) -> usize {
        self.terms
    }

    pub fn events_for(&self, term: &Term) -> &[Event] {
        let start = self.events.partition_point(|event| &event.term < term);
        let end = start + self.events[start..].partition_point(|event| &event.term == term);
        &self.events[start..end]
    }

    /// Folds this run's events for `term` at or below `seq` into `latest`,
    /// keeping the newest action per key. Keys whose latest visible action is
    /// a removal stay out of the resolved set, so later generations and
    /// replay runs can withdraw keys added by earlier segments.
    pub(crate) fn candidates(
        &self,
        term: &Term,
        seq: Sequence,
        latest: &mut BTreeMap<Key, (Sequence, Action)>,
    ) -> (usize, usize) {
        let matches = self.events_for(term);
        let mut additions = 0;
        for event in matches {
            if event.seq > seq {
                continue;
            }
            if event.action == Action::Add {
                additions += 1;
            }
            match latest.get(&event.key) {
                Some((known, _)) if *known >= event.seq => {}
                _ => {
                    latest.insert(event.key.clone(), (event.seq, event.action));
                }
            }
        }
        (matches.len(), additions)
    }
}

pub struct Events<'a> {
    heap: std::collections::BinaryHeap<std::cmp::Reverse<(&'a Event, usize)>>,
    run_tails: Vec<std::slice::Iter<'a, Event>>,
}

impl<'a> Events<'a> {
    pub fn merge(runs: &'a [Run]) -> Self {
        let mut run_tails: Vec<_> = runs.iter().map(|run| run.events().iter()).collect();
        let mut heap = std::collections::BinaryHeap::with_capacity(run_tails.len());
        for (index, run) in run_tails.iter_mut().enumerate() {
            if let Some(event) = run.next() {
                heap.push(std::cmp::Reverse((event, index)));
            }
        }
        Self { heap, run_tails }
    }
}

impl<'a> Iterator for Events<'a> {
    type Item = &'a Event;

    fn next(&mut self) -> Option<Self::Item> {
        let std::cmp::Reverse((event, index)) = self.heap.pop()?;
        if let Some(next) = self.run_tails[index].next() {
            self.heap.push(std::cmp::Reverse((next, index)));
        }
        Some(event)
    }
}
