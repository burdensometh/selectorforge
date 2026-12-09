use super::{Expression, Lookup};
use crate::posting::{Index, SearchWork, Term};
use crate::primary::Key;
use crate::{Result, Sequence};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug)]
pub struct TermWork {
    pub term: Term,
    pub prefix: bool,
    pub candidates: usize,
    pub physical: SearchWork,
}

#[derive(Debug)]
pub struct Plan {
    pub terms: Vec<TermWork>,
    pub physical: SearchWork,
    pub(super) candidates: Candidates,
}

#[derive(Debug)]
pub(super) enum Candidates {
    Universe,
    Indexed(BTreeSet<Key>),
}

impl Plan {
    pub fn build(index: &Index, namespace: &str, expr: &Expression, seq: Sequence) -> Result<Self> {
        let mut terms = Vec::new();
        let mut known = BTreeMap::new();
        let mut physical = SearchWork::default();
        for lookup in expr.lookups(namespace)? {
            let term = lookup.anchor().clone();
            let batch = if lookup.is_prefix() {
                index.prefix_candidates(&term, seq)
            } else {
                index.candidates(&term, seq)
            };
            physical.add(batch.work);
            terms.push(TermWork {
                term,
                prefix: lookup.is_prefix(),
                candidates: batch.keys.len(),
                physical: batch.work,
            });
            known.insert(lookup, batch.keys);
        }
        let candidates = combine(namespace, expr, &known)?;
        Ok(Self { terms, physical, candidates })
    }

    pub fn unique_candidates(&self) -> Option<usize> {
        match &self.candidates {
            Candidates::Universe => None,
            Candidates::Indexed(keys) => Some(keys.len()),
        }
    }

    pub fn is_scan(&self) -> bool {
        matches!(self.candidates, Candidates::Universe)
    }
}

fn combine(
    namespace: &str,
    expr: &Expression,
    known: &BTreeMap<Lookup, BTreeSet<Key>>,
) -> Result<Candidates> {
    match expr {
        Expression::All => Ok(Candidates::Universe),
        Expression::Eq { field, value } => {
            let lookup = Lookup::Exact(Term::new(namespace, field, value)?);
            Ok(Candidates::Indexed(known.get(&lookup).cloned().unwrap_or_default()))
        }
        Expression::Prefix { field, value } => {
            let lookup = Lookup::Prefix(Term::new(namespace, field, value)?);
            Ok(Candidates::Indexed(known.get(&lookup).cloned().unwrap_or_default()))
        }
        Expression::Or(children) => {
            let mut merged = BTreeSet::new();
            for child in children {
                match combine(namespace, child, known)? {
                    Candidates::Universe => return Ok(Candidates::Universe),
                    Candidates::Indexed(mut keys) => merged.append(&mut keys),
                }
            }
            Ok(Candidates::Indexed(merged))
        }
        Expression::And(children) => {
            let mut buckets = Vec::new();
            for child in children {
                if let Candidates::Indexed(keys) = combine(namespace, child, known)? {
                    buckets.push(keys);
                }
            }
            buckets.sort_by_key(BTreeSet::len);
            let mut buckets = buckets.into_iter();
            let Some(mut base) = buckets.next() else {
                return Ok(Candidates::Universe);
            };
            for other in buckets {
                base.retain(|key| other.contains(key));
                if base.is_empty() {
                    break;
                }
            }
            Ok(Candidates::Indexed(base))
        }
    }
}
