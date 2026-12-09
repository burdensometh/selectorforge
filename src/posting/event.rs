use crate::primary::{self, Change, Fields, Key, Prepared, Primary};
use crate::{Error, Result, Sequence};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Term {
    namespace: String,
    field: String,
    value: String,
}

impl Term {
    pub fn new(namespace: &str, field: &str, value: &str) -> Result<Self> {
        primary::validate_name("namespace", namespace, primary::MAX_KEY)?;
        primary::validate_name("attribute name", field, primary::MAX_FIELD)?;
        primary::validate_value(value)?;
        Ok(Self {
            namespace: namespace.to_owned(),
            field: field.to_owned(),
            value: value.to_owned(),
        })
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn field(&self) -> &str {
        &self.field
    }

    pub fn value(&self) -> &str {
        &self.value
    }

    fn validated(namespace: &str, field: &str, value: &str) -> Self {
        Self {
            namespace: namespace.to_owned(),
            field: field.to_owned(),
            value: value.to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Action {
    Add,
    Remove,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Event {
    pub term: Term,
    pub key: Key,
    pub seq: Sequence,
    pub action: Action,
}

impl Event {
    pub fn validate(&self) -> Result<()> {
        if self.term.namespace() != self.key.namespace() {
            return Err(Error::Corrupt("posting event crosses namespaces".into()));
        }
        if self.seq == 0 {
            return Err(Error::Corrupt("posting sequence zero is reserved".into()));
        }
        Ok(())
    }

    pub fn coordinate(&self) -> (&Term, &Key, Sequence) {
        (&self.term, &self.key, self.seq)
    }
}

fn terms(fields: Option<&Fields>) -> BTreeSet<(&str, &str)> {
    fields.into_iter().flat_map(Fields::terms).collect()
}

fn delta(
    change: &Change,
    old: Option<&Fields>,
    seq: Sequence,
    output: &mut Vec<Event>,
) {
    let before = terms(old);
    let after = terms(change.after.as_ref().map(|row| &row.fields));

    let mut append = |&(field, value): &(&str, &str), action| {
        output.push(Event {
            term: Term::validated(change.key.namespace(), field, value),
            key: change.key.clone(),
            seq,
            action,
        });
    };
    for removed in before.difference(&after) {
        append(removed, Action::Remove);
    }
    for added in after.difference(&before) {
        append(added, Action::Add);
    }
}

pub fn derive(primary: &Primary, batch: &Prepared) -> Vec<Event> {
    let mut events = Vec::new();
    for change in &batch.changes {
        let old = primary
            .at(&change.key, batch.seq - 1)
            .and_then(|version| version.row.as_ref())
            .map(|row| &row.fields);
        delta(change, old, batch.seq, &mut events);
    }
    events.sort_unstable();
    events
}

pub(crate) fn from_history(primary: &Primary, through: Sequence) -> Vec<Event> {
    let mut events = Vec::new();
    for (key, version) in primary.window(0, through) {
        let previous = primary.at(key, version.seq - 1);
        let change = Change {
            key: key.clone(),
            check: crate::primary::Check::Any,
            before: previous.map(|earlier| earlier.seq),
            baseline: previous.map(|earlier| earlier.seq),
            after: version.row.clone(),
            patch: None,
        };
        delta(
            &change,
            previous.and_then(|earlier| earlier.row.as_ref()).map(|row| &row.fields),
            version.seq,
            &mut events,
        );
    }
    events.sort_unstable();
    events
}
