use super::{Action, Event, Index, RunSource, Term};
use crate::primary::{Key, check_page_size};
use crate::{Error, Result, Sequence};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::slice;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TraceAfter<'a> {
    pub key: &'a Key,
    pub sequence: Sequence,
}

#[derive(Clone, Copy, Debug)]
pub struct TraceEntry<'a> {
    pub key: &'a Key,
    pub sequence: Sequence,
    pub action: Action,
    pub source: RunSource,
}

#[derive(Debug)]
pub struct TracePage<'a> {
    pub through: Sequence,
    pub entries: Vec<TraceEntry<'a>>,
    pub more: bool,
    pub runs: usize,
    pub events_examined: usize,
}

type Next<'a> = Reverse<(&'a Event, usize)>;

struct Merge<'a> {
    heap: BinaryHeap<Next<'a>>,
    tails: Vec<(RunSource, slice::Iter<'a, Event>)>,
}

impl<'a> Merge<'a> {
    fn new(index: &'a Index, term: &Term, after: Option<TraceAfter<'_>>) -> Self {
        let mut heap = BinaryHeap::new();
        let mut tails = Vec::new();
        for run in index.runs() {
            let events = run.events_for(term);
            let skip = after.map_or(0, |after| events.partition_point(|event| {
                (&event.key, event.seq) <= (after.key, after.sequence)
            }));
            let mut items = events[skip..].iter();
            if let Some(event) = items.next() {
                heap.push(Reverse((event, tails.len())));
                tails.push((run.source(), items));
            }
        }
        Self { heap, tails }
    }

    fn next(&mut self) -> Option<(&'a Event, RunSource)> {
        let Reverse((event, position)) = self.heap.pop()?;
        let (source, tail) = &mut self.tails[position];
        if let Some(next) = tail.next() {
            self.heap.push(Reverse((next, position)));
        }
        Some((event, *source))
    }
}

impl Index {
    pub fn trace<'a>(
        &'a self,
        term: &Term,
        through: Sequence,
        after: Option<TraceAfter<'_>>,
        limit: usize,
    ) -> Result<TracePage<'a>> {
        self.available()?;
        check_page_size(limit)?;
        if after.is_some_and(|after| after.key.namespace() != term.namespace()) {
            return Err(Error::Input("posting continuation belongs to another namespace".into()));
        }
        let mut merge = Merge::new(self, term, after);
        let mut page = TracePage {
            through,
            entries: Vec::with_capacity(limit),
            more: false,
            runs: merge.tails.len(),
            events_examined: 0,
        };
        while let Some((event, source)) = merge.next() {
            page.events_examined += 1;
            if event.seq > through {
                continue;
            }
            if page.entries.len() == limit {
                page.more = true;
                break;
            }
            page.entries.push(TraceEntry {
                key: &event.key,
                sequence: event.seq,
                action: event.action,
                source,
            });
        }
        Ok(page)
    }
}
