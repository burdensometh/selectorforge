use super::{Continuation, Page, Query, QueryStats};
use crate::primary::{Key, Version, check_page_size};
use crate::recovery::{DatabaseIdentity, ReadView};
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

    /// Re-open a walk from a continuation credential.
    ///
    /// The credential alone determines the view, query, page size and next
    /// position. The caller's `view` must still be capable of exposing the
    /// credential's snapshot; writes, flushes and compactions performed after
    /// the credential was minted do not change the result.
    pub fn resume(continuation: Continuation, view: ReadView) -> Result<Self> {
        let query = continuation.query()?;
        check_page_size(continuation.limit)?;
        Ok(Self {
            view,
            query,
            limit: continuation.limit,
            pages: continuation.pages,
            rows: continuation.rows,
            last: continuation.last.clone(),
            complete: continuation.complete,
        })
    }

    /// Capture the full state of this walk as a durable credential.
    pub fn continuation(&self, identity: &DatabaseIdentity) -> Result<Continuation> {
        Continuation::new(
            identity,
            self.view.sequence(),
            &self.query,
            self.limit,
            self.pages,
            self.rows,
            self.last.clone(),
            self.complete,
        )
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
