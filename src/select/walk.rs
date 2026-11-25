use super::{Page, Query, QueryStats};
use crate::primary::{Key, Version, check_page_size};
use crate::recovery::ReadView;
use crate::{Result, Sequence};

#[derive(Clone, Debug)]
pub struct Walk {
    view: ReadView,
    query: Query,
    limit: usize,
    pages: u64,
    rows: u64,
    last: Option<String>,
    complete: bool,
}

#[derive(Clone, Debug)]
pub struct WalkState {
    pub snapshot: Sequence,
    pub namespace: String,
    pub pages: u64,
    pub rows: u64,
    pub last: Option<String>,
    pub complete: bool,
}

#[derive(Debug)]
pub struct WalkPage {
    pub state: WalkState,
    pub keys: Vec<Key>,
    pub versions: Vec<Version>,
    pub remaining: usize,
    pub stats: QueryStats,
}

impl Walk {
    pub fn new(view: ReadView, query: Query, limit: usize) -> Result<Self> {
        check_page_size(limit)?;
        Ok(Self { view, query, limit, pages: 0, rows: 0, last: None, complete: false })
    }

    pub fn state(&self) -> WalkState {
        WalkState {
            snapshot: self.view.sequence(),
            namespace: self.query.window.namespace().to_owned(),
            pages: self.pages,
            rows: self.rows,
            last: self.last.clone(),
            complete: self.complete,
        }
    }

    pub fn step(&mut self) -> Result<WalkPage> {
        if self.complete {
            return Ok(WalkPage {
                state: self.state(),
                keys: Vec::new(),
                versions: Vec::new(),
                remaining: 0,
                stats: QueryStats::default(),
            });
        }

        let active = if let Some(after) = &self.last {
            Query {
                window: self.query.window.clone().after(after)?,
                expression: self.query.expression.clone(),
            }
        } else {
            self.query.clone()
        };
        let Page { rows, stats, resume_after, .. } = active.page(&self.view, self.limit)?;
        self.pages += 1;
        self.rows += rows.len() as u64;
        self.complete = resume_after.is_none();
        let keys: Vec<_> = rows.iter()
            .filter_map(|version| version.row.as_ref().map(|row| row.key.clone()))
            .collect();
        if let Some(last) = keys.last() {
            self.last = Some(last.id().to_owned());
        }
        let remaining = stats.matches - rows.len();
        let versions = rows.into_iter().cloned().collect();
        Ok(WalkPage { state: self.state(), keys, versions, remaining, stats })
    }
}
