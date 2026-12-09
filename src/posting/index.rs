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
    /// Set when the durable posting stream could not be read in full. Every
    /// index-backed query then reports `Unavailable` instead of silently
    /// answering from a partial or empty index.
    fault: Option<String>,
}

impl Index {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self { runs: Vec::new(), fault: Some(reason.into()) }
    }

    pub fn fault(&self) -> Option<&str> {
        self.fault.as_deref()
    }

    pub fn is_available(&self) -> bool {
        self.fault.is_none()
    }

    /// Build a self-contained index from a canonical posting event sequence.
    /// Used when rebuilding derived postings from the primary row history.
    pub fn from_events(events: Vec<Event>) -> Result<Self> {
        if events.is_empty() {
            return Ok(Self::default());
        }
        let mut events = events;
        events.sort_unstable();
        Ok(Self { runs: vec![Run::new(RunSource::Replay, events)?], fault: None })
    }

    pub(crate) fn available(&self) -> Result<()> {
        match &self.fault {
            None => Ok(()),
            Some(reason) => Err(Error::Unavailable(format!(
                "attribute index is unavailable: {reason}; rebuild the index"
            ))),
        }
    }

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

    pub fn candidates(&self, term: &Term, seq: Sequence) -> Result<CandidateSet> {
        self.available()?;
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
        Ok(candidates)
    }

    pub fn membership(&self, term: &Term, seq: Sequence) -> Result<BTreeSet<Key>> {
        self.available()?;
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
