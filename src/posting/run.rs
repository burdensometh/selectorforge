use super::{Action, Event, Term};
use crate::{Error, Result, Sequence};
use std::collections::BTreeSet;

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

    /// Every event whose term belongs to the same namespace and field and whose
    /// value begins with the anchor value's UTF-8 bytes. The events are sorted
    /// by term, so the matching terms form one contiguous slice found with two
    /// binary searches; terms outside the prefix range are never touched.
    pub(crate) fn events_for_prefix(&self, anchor: &Term) -> &[Event] {
        let start = self
            .events
            .partition_point(|event| term_key(event) < term_key_of(anchor));
        let end = start
            + self.events[start..].partition_point(|event| shares_prefix(event, anchor));
        &self.events[start..end]
    }

    pub(crate) fn candidates(
        &self,
        term: &Term,
        seq: Sequence,
        keys: &mut BTreeSet<crate::primary::Key>,
    ) -> (usize, usize) {
        let matches = self.events_for(term);
        let mut additions = 0;
        for event in matches {
            if event.seq <= seq && event.action == Action::Add {
                keys.insert(event.key.clone());
                additions += 1;
            }
        }
        (matches.len(), additions)
    }

    pub(crate) fn prefix_candidates(
        &self,
        prefix: &Term,
        seq: Sequence,
        keys: &mut BTreeSet<crate::primary::Key>,
    ) -> (usize, usize) {
        let matches = self.events_for_prefix(prefix);
        let mut additions = 0;
        for event in matches {
            if event.seq <= seq && event.action == Action::Add {
                keys.insert(event.key.clone());
                additions += 1;
            }
        }
        (matches.len(), additions)
    }
}

fn term_key_of(term: &Term) -> (&str, &str, &[u8]) {
    (term.namespace(), term.field(), term.value().as_bytes())
}

fn term_key(event: &Event) -> (&str, &str, &[u8]) {
    term_key_of(&event.term)
}

fn shares_prefix(event: &Event, anchor: &Term) -> bool {
    event.term.namespace() == anchor.namespace()
        && event.term.field() == anchor.field()
        && event.term.value().as_bytes().starts_with(anchor.value().as_bytes())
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
