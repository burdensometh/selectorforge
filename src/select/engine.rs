use super::plan::Candidates;
use super::{Expression, Plan, TermWork};
use crate::posting::SearchWork;
use crate::primary::{Key, KeyWindow, Version, check_page_size};
use crate::recovery::ReadView;
use crate::{Result, Sequence};

#[derive(Clone, Debug)]
pub struct Query {
    pub window: KeyWindow,
    pub expression: Expression,
}

#[derive(Clone, Debug, Default)]
pub struct QueryStats {
    pub scanned: bool,
    pub physical: SearchWork,
    pub candidates: usize,
    pub checked_rows: usize,
    pub false_positives: usize,
    pub matches: usize,
}

#[derive(Debug)]
pub struct Page<'a> {
    pub snapshot: Sequence,
    pub rows: Vec<&'a Version>,
    pub resume_after: Option<String>,
    pub stats: QueryStats,
}

#[derive(Debug)]
pub struct Count {
    pub snapshot: Sequence,
    pub stats: QueryStats,
}

impl Query {
    pub fn new(window: KeyWindow, expression: Expression) -> Result<Self> {
        expression.validate()?;
        Ok(Self { window, expression })
    }

    pub fn plan(&self, view: &ReadView) -> Result<Plan> {
        Plan::build(view.index(), self.window.namespace(), &self.expression, view.sequence())
    }

    pub fn count(&self, view: &ReadView) -> Result<Count> {
        let stats = self.visit(view, |_| {});
        Ok(Count { snapshot: view.sequence(), stats: stats? })
    }

    pub fn page<'a>(&self, view: &'a ReadView, limit: usize) -> Result<Page<'a>> {
        check_page_size(limit)?;
        let mut rows = Vec::with_capacity(limit);
        let stats = self.visit(view, |version| {
            if rows.len() < limit {
                rows.push(version);
            }
        })?;
        let resume_after = if stats.matches > limit {
            rows.last()
                .and_then(|version| version.row.as_ref())
                .map(|row| row.key.id().to_owned())
        } else {
            None
        };
        Ok(Page { snapshot: view.sequence(), rows, resume_after, stats })
    }

    pub fn explain(&self, view: &ReadView) -> Result<Vec<TermWork>> {
        Ok(self.plan(view)?.terms)
    }

    fn visit<'a>(
        &self,
        view: &'a ReadView,
        mut matching: impl FnMut(&'a Version),
    ) -> Result<QueryStats> {
        let plan = self.plan(view)?;
        let mut stats = QueryStats {
            scanned: plan.is_scan(),
            physical: plan.physical,
            ..QueryStats::default()
        };
        match plan.candidates {
            Candidates::Universe => {
                for (key, version) in view.primary().scan(&self.window, view.sequence()) {
                    stats.candidates += 1;
                    self.verify(key, Some(version), &mut stats, &mut matching);
                }
            }
            Candidates::Indexed(keys) => {
                for key in keys {
                    if self.window.contains(&key) {
                        stats.candidates += 1;
                        self.verify(&key, view.get(&key), &mut stats, &mut matching);
                    }
                }
            }
        }
        Ok(stats)
    }

    fn verify<'a>(
        &self,
        key: &Key,
        version: Option<&'a Version>,
        stats: &mut QueryStats,
        matching: &mut impl FnMut(&'a Version),
    ) {
        stats.checked_rows += 1;
        if let Some(version) = version {
            if let Some(row) = &version.row {
                if self.expression.matches_key(self.window.namespace(), key, &row.fields) {
                    stats.matches += 1;
                    matching(version);
                    return;
                }
            }
        }
        stats.false_positives += 1;
    }
}
