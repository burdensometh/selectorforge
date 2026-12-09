use super::{Action, Event, Events, Run, RunSource, Term};
use crate::primary::Key;
use crate::{Error, Result, Sequence};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SearchWork {
    pub runs: usize,
    pub segment_runs: usize,
    pub events: usize,
    pub additions: usize,
}

impl SearchWork {
    pub fn add(&mut self, other: Self) {
        self.runs += other.runs;
        self.segment_runs += other.segment_runs;
        self.events += other.events;
        self.additions += other.additions;
    }
}

#[derive(Debug, Default)]
pub struct CandidateSet {
    pub keys: BTreeSet<Key>,
    pub work: SearchWork,
}

#[derive(Clone, Debug, Default)]
pub struct Index {
    runs: Vec<Run>,
}

impl Index {
    pub fn add_segment(&mut self, generation: u64, events: Vec<Event>) -> Result<()> {
        if self.runs.iter().any(|run| run.source() == RunSource::Segment(generation)) {
            return Err(Error::Corrupt(format!("duplicate posting run {generation}")));
        }
        self.runs.push(Run::new(RunSource::Segment(generation), events)?);
        Ok(())
    }

    pub fn add_replay(&mut self, mut events: Vec<Event>) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        events.sort_unstable();
        self.runs.push(Run::new(RunSource::Replay, events)?);
        Ok(())
    }

    pub fn runs(&self) -> &[Run] {
        &self.runs
    }

    pub fn event_count(&self) -> usize {
        self.runs.iter().map(|run| run.events().len()).sum()
    }

    pub fn events(&self) -> Events<'_> {
        Events::merge(&self.runs)
    }

    pub fn window(&self, after: Sequence, through: Sequence) -> impl Iterator<Item = &Event> {
        self.events().filter(move |event| event.seq > after && event.seq <= through)
    }

    /// Resolves the keys that still carry `term` at `seq`: every run folds its
    /// events at or below `seq` into one latest-action-per-key table, and only
    /// keys whose newest visible action is an addition remain candidates. This
    /// must agree with [`Index::membership`], which independently re-resolves
    /// the same history and rejects duplicate coordinates.
    pub fn candidates(&self, term: &Term, seq: Sequence) -> CandidateSet {
        let mut candidates = CandidateSet::default();
        let mut latest = BTreeMap::<Key, (Sequence, Action)>::new();
        for run in &self.runs {
            let (events, additions) = run.candidates(term, seq, &mut latest);
            candidates.work.runs += 1;
            if matches!(run.source(), RunSource::Segment(_)) {
                candidates.work.segment_runs += 1;
            }
            candidates.work.events += events;
            candidates.work.additions += additions;
        }
        candidates.keys = latest
            .into_iter()
            .filter_map(|(key, (_, action))| (action == Action::Add).then_some(key))
            .collect();
        candidates
    }

    pub fn membership(&self, term: &Term, seq: Sequence) -> Result<BTreeSet<Key>> {
        let mut by_key = BTreeMap::<Key, (Sequence, Action)>::new();
        for run in &self.runs {
            for event in run.events_for(term).iter().filter(|event| event.seq <= seq) {
                if let Some((latest, _)) = by_key.get(&event.key) {
                    if *latest == event.seq {
                        return Err(Error::Corrupt(format!(
                            "duplicate posting coordinate for {} at {}",
                            event.key, event.seq
                        )));
                    }
                    if *latest > event.seq {
                        continue;
                    }
                }
                by_key.insert(event.key.clone(), (event.seq, event.action));
            }
        }
        Ok(by_key
            .into_iter()
            .filter_map(|(key, (_, action))| (action == Action::Add).then_some(key))
            .collect())
    }
}
