use super::ReadView;
use crate::posting::Term;
use crate::primary::{Key, KeyWindow};
use crate::{Error, Result, Sequence};
use std::collections::{BTreeMap, BTreeSet};

const MAX_COMPARE_TERMS: usize = 64;

#[derive(Clone, Debug)]
pub struct MembershipCheck {
    pub term: Term,
    pub rows: usize,
    pub postings: usize,
    pub missing: usize,
    pub extra: usize,
    pub missing_examples: Vec<Key>,
    pub extra_examples: Vec<Key>,
}

impl MembershipCheck {
    pub fn consistent(&self) -> bool {
        self.missing == 0 && self.extra == 0
    }
}

#[derive(Clone, Debug)]
pub struct MembershipReport {
    pub sequence: Sequence,
    pub namespace: String,
    pub rows_examined: usize,
    pub terms: Vec<MembershipCheck>,
}

impl MembershipReport {
    pub fn consistent(&self) -> bool {
        self.terms.iter().all(MembershipCheck::consistent)
    }
}

impl ReadView {
    pub fn reconcile_membership(
        &self,
        namespace: &str,
        terms: impl IntoIterator<Item = Term>,
        max_examples: usize,
    ) -> Result<MembershipReport> {
        let mut expected = BTreeMap::<Term, BTreeSet<Key>>::new();
        for term in terms {
            if term.namespace() != namespace {
                return Err(Error::Input("reconcile terms must share one namespace".into()));
            }
            if expected.insert(term, BTreeSet::new()).is_some() {
                return Err(Error::Input("reconcile terms must be distinct".into()));
            }
            if expected.len() > MAX_COMPARE_TERMS {
                return Err(Error::Limit(format!("reconcile allows at most {MAX_COMPARE_TERMS} terms")));
            }
        }
        if expected.is_empty() {
            return Err(Error::Input("reconcile requires at least one term".into()));
        }
        if max_examples > 32 {
            return Err(Error::Limit("reconcile allows at most 32 difference examples per term".into()));
        }
        let window = KeyWindow::new(namespace)?;
        let mut rows_examined = 0;
        for (key, version) in self.primary().scan(&window, self.sequence()) {
            let row = version.row.as_ref().expect("scan returns live rows");
            rows_examined += 1;
            for (term, keys) in &mut expected {
                if row.fields.matches(term.field(), term.value()) {
                    keys.insert(key.clone());
                }
            }
        }

        let mut reports = Vec::with_capacity(expected.len());
        for (term, rows) in expected {
            let postings = self.index().membership(&term, self.sequence())?;
            let missing = rows.difference(&postings);
            let extra = postings.difference(&rows);
            reports.push(MembershipCheck {
                term,
                rows: rows.len(),
                postings: postings.len(),
                missing: missing.clone().count(),
                extra: extra.clone().count(),
                missing_examples: missing.take(max_examples).cloned().collect(),
                extra_examples: extra.take(max_examples).cloned().collect(),
            });
        }
        Ok(MembershipReport {
            sequence: self.sequence(),
            namespace: namespace.to_owned(),
            rows_examined,
            terms: reports,
        })
    }
}
