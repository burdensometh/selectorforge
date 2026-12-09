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

    pub fn candidates(&self, term: &Term, seq: Sequence) -> CandidateSet {
        let mut candidates = CandidateSet::default();
        for run in &self.runs {
            let (events, additions) = run.candidates(term, seq, &mut candidates.keys);
            candidates.work.runs += 1;
            if matches!(run.source(), RunSource::Segment(_)) {
                candidates.work.segment_runs += 1;
            }
            candidates.work.events += events;
            candidates.work.additions += additions;
        }
        candidates
    }

    /// Candidates for every term sharing the anchor's namespace, field, and
    /// UTF-8 value prefix. Each run narrows to the matching term range with
    /// binary searches, so terms outside the prefix range never enter the
    /// candidate flow.
    pub fn prefix_candidates(&self, prefix: &Term, seq: Sequence) -> CandidateSet {
        let mut candidates = CandidateSet::default();
        for run in &self.runs {
            let (events, additions) = run.prefix_candidates(prefix, seq, &mut candidates.keys);
            candidates.work.runs += 1;
            if matches!(run.source(), RunSource::Segment(_)) {
                candidates.work.segment_runs += 1;
            }
            candidates.work.events += events;
            candidates.work.additions += additions;
        }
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
