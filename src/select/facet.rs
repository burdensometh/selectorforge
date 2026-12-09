use super::expression::Expression;
use crate::posting::{SearchWork, Term};
use crate::primary::{Key, KeyWindow, MAX_FIELD, MAX_TERMS, Version, validate_name};
use crate::recovery::ReadView;
use crate::{Error, Result, Sequence};
use std::collections::{BTreeMap, BTreeSet};

/// A navigation facet asks, for every listed value of one attribute, how many
/// records would remain visible if that value were chosen. At most
/// [`MAX_FACETS`] attributes may be requested in one report.
pub const MAX_FACETS: usize = 16;

#[derive(Clone, Debug)]
pub struct FacetRequest {
    pub field: String,
    pub values: Vec<String>,
}

impl FacetRequest {
    pub fn new(field: impl Into<String>, values: Vec<String>) -> Result<Self> {
        let field = field.into();
        validate_name("attribute name", &field, MAX_FIELD)?;
        if values.is_empty() {
            return Err(Error::Input(format!("facet {field:?} requests no values")));
        }
        let mut distinct = BTreeSet::new();
        for value in &values {
            if !distinct.insert(value.as_str()) {
                return Err(Error::Input(format!("facet {field:?} repeats value {value:?}")));
            }
        }
        Ok(Self { field, values })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FacetValueCount {
    pub field: String,
    pub value: String,
    pub count: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FacetResult {
    pub field: String,
    pub values: Vec<FacetValueCount>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FacetStats {
    /// True when at least one evaluated selector could not use the posting
    /// index and had to scan the primary namespace.
    pub scanned: bool,
    pub physical: SearchWork,
    /// Distinct candidate primary keys gathered from every selector.
    pub candidates: usize,
    /// Distinct primary rows actually read for verification. Each candidate
    /// key is read at most once even when many facets share it.
    pub checked_rows: usize,
    /// Candidate keys whose visible primary row rejected every selector.
    pub false_positives: usize,
    /// Distinct keys whose visible row satisfied at least one selector.
    pub matches: usize,
}

#[derive(Clone, Debug)]
pub struct FacetReport {
    pub snapshot: Sequence,
    /// Records matching the full current filter (all selected attributes).
    pub base_matches: usize,
    pub facets: Vec<FacetResult>,
    pub stats: FacetStats,
}

#[derive(Clone, Debug)]
pub struct FacetQuery {
    pub window: KeyWindow,
    /// The currently applied navigation filter. Selections on the same
    /// attribute combine as a union; different attributes intersect.
    pub base: Expression,
    pub facets: Vec<FacetRequest>,
}

impl FacetQuery {
    pub fn new(window: KeyWindow, base: Expression, facets: Vec<FacetRequest>) -> Result<Self> {
        base.validate()?;
        if facets.is_empty() {
            return Err(Error::Input("facet report requires at least one attribute".into()));
        }
        if facets.len() > MAX_FACETS {
            return Err(Error::Limit(format!("facet report allows at most {MAX_FACETS} attributes")));
        }
        let mut seen = BTreeSet::new();
        let mut total_values = 0usize;
        for facet in &facets {
            if !seen.insert(facet.field.as_str()) {
                return Err(Error::Input(format!("repeated facet attribute {:?}", facet.field)));
            }
            total_values += facet.values.len();
        }
        if total_values > MAX_TERMS {
            return Err(Error::Limit("facet report requests too many distinct values".into()));
        }
        Ok(Self { window, base, facets })
    }

    pub fn run(&self, view: &ReadView) -> Result<FacetReport> {
        let namespace = self.window.namespace().to_owned();
        let seq = view.sequence();

        // Every evaluated selector shares one pass over the posting index and
        // one primary-row cache. The first selector is the unmodified current
        // filter; every following selector answers one concrete facet value by
        // dropping that value's attribute from the filter and re-adding the
        // single value, so other attribute constraints stay in force.
        let mut selectors: Vec<Expression> = Vec::with_capacity(
            1 + self.facets.iter().map(|facet| facet.values.len()).sum::<usize>(),
        );
        selectors.push(self.base.clone());
        // (facet index, value index) for each selector after the base.
        let mut coordinates: Vec<(usize, usize)> = Vec::new();
        for (facet_index, facet) in self.facets.iter().enumerate() {
            let relaxed = relax(&self.base, &facet.field)?;
            for (value_index, value) in facet.values.iter().enumerate() {
                let choice = Expression::Eq {
                    field: facet.field.clone(),
                    value: value.clone(),
                };
                let selector = match &relaxed {
                    Expression::All => choice,
                    other => Expression::And(vec![other.clone(), choice]),
                };
                selector.validate()?;
                selectors.push(selector);
                coordinates.push((facet_index, value_index));
            }
        }

        // Read every posting term the whole report needs exactly once; sharing
        // one work map means a term used by several selectors is fetched once.
        let mut work = SearchWork::default();
        let mut postings: BTreeMap<Term, BTreeSet<Key>> = BTreeMap::new();
        let mut terms = BTreeSet::new();
        for expression in &selectors {
            for term in expression.terms(&namespace)? {
                terms.insert(term);
            }
        }
        for term in terms {
            let batch = view.index().candidates(&term, seq);
            work.add(batch.work);
            postings.insert(term, batch.keys);
        }

        let mut scanned = false;
        let mut universe: BTreeSet<Key> = BTreeSet::new();
        let mut candidate_sets: Vec<BTreeSet<Key>> = Vec::with_capacity(selectors.len());
        for expression in &selectors {
            match combine_candidates(&namespace, expression, &postings)? {
                Some(mut keys) => {
                    keys.retain(|key| self.window.contains(key));
                    universe.extend(keys.iter().cloned());
                    candidate_sets.push(keys);
                }
                None => {
                    scanned = true;
                    candidate_sets.push(BTreeSet::new());
                }
            }
        }

        // The candidate cache reads each primary key at most once across every
        // facet. A universe selector is bounded by the primary scan, which
        // yields exactly the live, in-window rows at this snapshot.
        let mut cache = RowCache::new(view, &self.window);
        if scanned {
            for (key, version) in view.primary().scan(&self.window, seq) {
                cache.observe_scan(key, version);
                universe.insert(key.clone());
            }
        }
        for key in &universe {
            cache.verify(key);
        }

        // Each selector is now evaluated against the cached primary rows, so
        // the posting index only proposes candidates and never decides counts.
        let mut counts: Vec<usize> = Vec::with_capacity(selectors.len());
        for (index, expression) in selectors.iter().enumerate() {
            let count = if matches!(expression, Expression::All) {
                universe.iter().filter(|key| cache.is_live(key)).count()
            } else {
                candidate_sets[index]
                    .iter()
                    .filter(|key| cache.matches(key, expression))
                    .count()
            };
            counts.push(count);
        }

        let base_matches = counts[0];
        let mut facets = self
            .facets
            .iter()
            .map(|facet| FacetResult {
                field: facet.field.clone(),
                values: Vec::with_capacity(facet.values.len()),
            })
            .collect::<Vec<_>>();
        for (selector_index, (facet_index, value_index)) in coordinates.iter().enumerate() {
            let facet = &self.facets[*facet_index];
            facets[*facet_index].values.push(FacetValueCount {
                field: facet.field.clone(),
                value: facet.values[*value_index].clone(),
                count: counts[selector_index + 1],
            });
        }

        let stats = FacetStats {
            scanned,
            physical: work,
            candidates: universe.len(),
            checked_rows: cache.checked_rows,
            false_positives: cache.false_positives(),
            matches: cache.matched_any(),
        };
        Ok(FacetReport {
            snapshot: seq,
            base_matches,
            facets,
            stats,
        })
    }
}

/// Removes every equality term bound to `drop_field` from an AND-of-equalities
/// navigation filter, leaving all other attribute constraints in force.
fn relax(base: &Expression, drop_field: &str) -> Result<Expression> {
    fn strip(expression: &Expression, drop_field: &str) -> Expression {
        match expression {
            Expression::All => Expression::All,
            Expression::Eq { field, .. } if field == drop_field => Expression::All,
            Expression::Eq { .. } => expression.clone(),
            Expression::Or(children) => {
                let kept: Vec<Expression> = children
                    .iter()
                    .map(|child| strip(child, drop_field))
                    .filter(|child| !matches!(child, Expression::All))
                    .collect();
                match kept.len() {
                    0 => Expression::All,
                    1 => kept.into_iter().next().expect("one kept OR child"),
                    _ => Expression::Or(kept),
                }
            }
            Expression::And(children) => {
                let kept: Vec<Expression> = children
                    .iter()
                    .map(|child| strip(child, drop_field))
                    .filter(|child| !matches!(child, Expression::All))
                    .collect();
                match kept.len() {
                    0 => Expression::All,
                    1 => kept.into_iter().next().expect("one kept AND child"),
                    _ => Expression::And(kept),
                }
            }
        }
    }
    let relaxed = strip(base, drop_field);
    relaxed.validate()?;
    Ok(relaxed)
}

/// Builds the candidate key set for a selector from prefetched posting sets.
/// `None` means the selector matches the whole namespace and needs a scan.
fn combine_candidates(
    namespace: &str,
    expression: &Expression,
    postings: &BTreeMap<Term, BTreeSet<Key>>,
) -> Result<Option<BTreeSet<Key>>> {
    match expression {
        Expression::All => Ok(None),
        Expression::Eq { field, value } => {
            let term = Term::new(namespace, field, value)?;
            Ok(Some(postings.get(&term).cloned().unwrap_or_default()))
        }
        Expression::Or(children) => {
            let mut merged = BTreeSet::new();
            for child in children {
                match combine_candidates(namespace, child, postings)? {
                    Some(mut keys) => merged.append(&mut keys),
                    None => return Ok(None),
                }
            }
            Ok(Some(merged))
        }
        Expression::And(children) => {
            let mut buckets: Vec<BTreeSet<Key>> = Vec::new();
            for child in children {
                let Some(keys) = combine_candidates(namespace, child, postings)? else {
                    return Ok(None);
                };
                buckets.push(keys);
            }
            buckets.sort_by_key(BTreeSet::len);
            let mut buckets = buckets.into_iter();
            let Some(mut base) = buckets.next() else {
                return Ok(None);
            };
            for other in buckets {
                base.retain(|key| other.contains(key));
            }
            Ok(Some(base))
        }
    }
}

enum CachedRow<'a> {
    /// No visible live row: the key was deleted, never existed, or is a
    /// posting false positive at this snapshot.
    Missing,
    Live(&'a crate::primary::Row),
}

/// Memoizes primary-row reads for the whole report. The first time a key is
/// needed its row is read once; every later selector and facet value reuses
/// the cached row instead of touching the primary store again.
struct RowCache<'a> {
    view: &'a ReadView,
    window: &'a KeyWindow,
    rows: BTreeMap<Key, CachedRow<'a>>,
    checked_rows: usize,
}

impl<'a> RowCache<'a> {
    fn new(view: &'a ReadView, window: &'a KeyWindow) -> Self {
        Self {
            view,
            window,
            rows: BTreeMap::new(),
            checked_rows: 0,
        }
    }

    /// Records a row handed out by a primary scan without performing a second
    /// lookup for the same key.
    fn observe_scan(&mut self, key: &Key, version: &'a Version) {
        if self.rows.contains_key(key) {
            return;
        }
        self.checked_rows += 1;
        let row = version
            .row
            .as_ref()
            .filter(|_| key.namespace() == self.window.namespace());
        self.rows.insert(
            key.clone(),
            row.map_or(CachedRow::Missing, CachedRow::Live),
        );
    }

    /// Reads and caches the visible primary row for a posting candidate.
    fn verify(&mut self, key: &Key) {
        if self.rows.contains_key(key) {
            return;
        }
        self.checked_rows += 1;
        let row = self.view.get(key).and_then(|version| version.row.as_ref()).filter(|_| {
            key.namespace() == self.window.namespace() && self.window.contains(key)
        });
        self.rows.insert(
            key.clone(),
            row.map_or(CachedRow::Missing, CachedRow::Live),
        );
    }

    fn is_live(&self, key: &Key) -> bool {
        matches!(self.rows.get(key), Some(CachedRow::Live(_)))
    }

    /// Evaluates a selector against the cached row. A key that never reached a
    /// live row cannot match any equality filter.
    fn matches(&self, key: &Key, expression: &Expression) -> bool {
        match self.rows.get(key) {
            Some(CachedRow::Live(row)) => {
                expression.matches_key(self.window.namespace(), key, &row.fields)
            }
            _ => false,
        }
    }

    fn false_positives(&self) -> usize {
        self.rows.values().filter(|row| matches!(row, CachedRow::Missing)).count()
    }

    fn matched_any(&self) -> usize {
        self.rows.values().filter(|row| matches!(row, CachedRow::Live(_))).count()
    }
}
