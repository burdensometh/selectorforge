//! Durable, self-contained read continuations.
//!
//! A [`Continuation`] captures everything needed to reproduce one paginated
//! selection after the reading process exits: the database identity, the
//! snapshot sequence that pins the logical view, the namespace, the exact
//! selector expression, the window bounds, the page size, and the position of
//! the last returned row.
//!
//! The encoded form is a single opaque string. It is authenticated with the
//! database's sealing key, so a credential minted by one database is rejected
//! by every other database even when both hold the same sequences and row
//! keys. A caller that continues with a different namespace or selector
//! receives an explicit rejection instead of a silently divergent view.

use crate::journal::binary::{Decoder, Encoder};
use crate::primary::{KeyWindow, MAX_KEY, MAX_PAGE};
use crate::recovery::identity::{DatabaseIdentity, hex, tags_equal, unhex};
use crate::recovery::ReadView;
use crate::select::{Expression, Query, parse};
use crate::{Error, Result, Sequence};
use std::fmt;

const TOKEN_PREFIX: &str = "sfc1";
const TOKEN_FORMAT: u8 = 1;
const TAG_BYTES: usize = 8;
const TOKEN_MAX: usize = 512 * 1024;
const EXPRESSION_MAX: usize = 32 * 1024;

/// One decoded continuation credential.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Continuation {
    /// Identifier of the database that minted the credential.
    pub database: [u8; 16],
    /// Sequence that pins the logical view for the whole walk.
    pub snapshot: Sequence,
    /// Namespace the selection is scoped to.
    pub namespace: String,
    /// Exact selector expression that produced the rows.
    pub expression: Expression,
    /// Inclusive key prefix bound, empty when unset.
    pub prefix: String,
    /// Exclusive lower key bound, when set.
    pub after: Option<String>,
    /// Exclusive upper key bound, when set.
    pub before: Option<String>,
    /// Page size used for every step.
    pub limit: usize,
    /// Position of the last row already returned, absent on the first page.
    pub last: Option<String>,
    /// Number of pages already consumed.
    pub pages: u64,
    /// Number of rows already returned.
    pub rows: u64,
    /// Whether this credential points one step past the final page.
    pub complete: bool,
}

impl Continuation {
    /// Capture the full state of a paginated selection.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        identity: &DatabaseIdentity,
        snapshot: Sequence,
        query: &Query,
        limit: usize,
        pages: u64,
        rows: u64,
        last: Option<String>,
        complete: bool,
    ) -> Result<Self> {
        if !(1..=MAX_PAGE).contains(&limit) {
            return Err(Error::Input("page size is out of range".into()));
        }
        let window = &query.window;
        let continuation = Self {
            database: identity.id(),
            snapshot,
            namespace: window.namespace().to_owned(),
            expression: query.expression.clone(),
            prefix: window.key_prefix().to_owned(),
            after: window.after_key().map(str::to_owned),
            before: window.before_key().map(str::to_owned),
            limit,
            last,
            pages,
            rows,
            complete,
        };
        continuation.verify()?;
        Ok(continuation)
    }

    /// Capture a selection that has not produced a page yet.
    pub fn mint(identity: &DatabaseIdentity, view: &ReadView, query: &Query, limit: usize) -> Result<Self> {
        Self::new(identity, view.sequence(), query, limit, 0, 0, None, false)
    }

    /// The canonical selector text this credential replays.
    pub fn selector(&self) -> String {
        self.expression.to_string()
    }

    /// Rebuild the query described by this credential, including the stored
    /// window bounds but not the paging position.
    pub fn query(&self) -> Result<Query> {
        let mut window = KeyWindow::new(&self.namespace)?;
        if !self.prefix.is_empty() {
            window = window.prefix(&self.prefix)?;
        }
        if let Some(after) = &self.after {
            window = window.after(after)?;
        }
        if let Some(before) = &self.before {
            window = window.before(before)?;
        }
        Query::new(window, self.expression.clone())
    }

    /// Rebuild the query for the page that follows the stored position.
    pub fn next_query(&self) -> Result<Query> {
        let query = self.query()?;
        let Some(last) = &self.last else {
            return Ok(query);
        };
        Ok(Query {
            window: query.window.after(last)?,
            expression: query.expression,
        })
    }

    /// Verify that the caller's namespace and selector match this credential.
    ///
    /// Callers either replay the exact same request or receive an explicit
    /// rejection; they never silently read a different query.
    pub fn expect(&self, namespace: &str, selector: &str) -> Result<()> {
        if namespace != self.namespace {
            return Err(Error::Conflict(format!(
                "continuation is scoped to namespace {:?}, not {:?}",
                self.namespace, namespace
            )));
        }
        let requested = parse(selector)?;
        if requested != self.expression {
            return Err(Error::Conflict(
                "continuation selector differs from the requesting query".into(),
            ));
        }
        Ok(())
    }

    /// Record one stepped page. `last` is the final returned key, or `None`
    /// when the page was empty.
    pub fn advance(&mut self, last: Option<&str>, row_count: usize, complete: bool) {
        self.pages += 1;
        self.rows += row_count as u64;
        if let Some(last) = last {
            self.last = Some(last.to_owned());
        }
        self.complete = complete;
    }

    /// Seal this credential for the given database.
    pub fn encode(&self, identity: &DatabaseIdentity) -> Result<String> {
        let body = self.body()?;
        let tag = identity.authenticate(&body);
        let mut encoder = Encoder::default();
        encoder.u8(TOKEN_FORMAT);
        encoder.bytes(&tag);
        encoder.bytes(&body);
        let payload = encoder.finish();
        Ok(format!("{TOKEN_PREFIX}.{}", hex(&payload)))
    }

    /// Open a credential for the given database, verifying the seal.
    pub fn decode(token: &str, identity: &DatabaseIdentity) -> Result<Self> {
        if token.len() > TOKEN_MAX {
            return Err(Error::Limit("continuation exceeds byte limit".into()));
        }
        let Some(rest) = token.strip_prefix(TOKEN_PREFIX).and_then(|rest| rest.strip_prefix('.')) else {
            return Err(Error::Input(format!("continuation must begin with {TOKEN_PREFIX}.")));
        };
        let payload = unhex(rest, "continuation")?;
        if payload.len() < 1 + TAG_BYTES {
            return Err(Error::Input("continuation is truncated".into()));
        }
        if payload[0] != TOKEN_FORMAT {
            return Err(Error::Input("unsupported continuation version".into()));
        }
        let tag = &payload[1..1 + TAG_BYTES];
        let body = &payload[1 + TAG_BYTES..];
        if !tags_equal(tag, &identity.authenticate(body)) {
            return Err(Error::Conflict(
                "continuation was not minted by this database".into(),
            ));
        }
        let continuation = Self::from_body(body)?;
        if !tags_equal(&continuation.database, &identity.id()) {
            return Err(Error::Conflict(
                "continuation names a different database".into(),
            ));
        }
        continuation.verify()?;
        Ok(continuation)
    }

    fn verify(&self) -> Result<()> {
        if self.namespace.len() > MAX_KEY {
            return Err(Error::Input("continuation namespace is too long".into()));
        }
        if !(1..=MAX_PAGE).contains(&self.limit) {
            return Err(Error::Input("continuation page size is out of range".into()));
        }
        self.expression.validate()?;
        self.query()?;
        if let Some(last) = &self.last {
            crate::primary::validate_name("continuation position", last, MAX_KEY)?;
        }
        Ok(())
    }

    fn body(&self) -> Result<Vec<u8>> {
        let selector = self.expression.to_string();
        if selector.len() > EXPRESSION_MAX {
            return Err(Error::Limit("selector expression exceeds byte limit".into()));
        }
        let mut encoder = Encoder::default();
        encoder.bytes(&self.database);
        encoder.u64(self.snapshot);
        encoder.string(&self.namespace)?;
        encoder.string(&selector)?;
        encoder.string(&self.prefix)?;
        encoder.string(self.after.as_deref().unwrap_or(""))?;
        encoder.u8(u8::from(self.after.is_some()));
        encoder.string(self.before.as_deref().unwrap_or(""))?;
        encoder.u8(u8::from(self.before.is_some()));
        encoder.u64(self.limit as u64);
        encoder.string(self.last.as_deref().unwrap_or(""))?;
        encoder.u8(u8::from(self.last.is_some()));
        encoder.u64(self.pages);
        encoder.u64(self.rows);
        encoder.u8(u8::from(self.complete));
        Ok(encoder.finish())
    }

    fn from_body(body: &[u8]) -> Result<Self> {
        let mut decoder = Decoder::new(body);
        let mut database = [0u8; 16];
        database.copy_from_slice(decoder.take(16)?);
        let snapshot = decoder.u64()?;
        let namespace = decoder.string(MAX_KEY)?;
        let selector = decoder.string(EXPRESSION_MAX)?;
        let expression = parse(&selector)?;
        let prefix = decoder.string(MAX_KEY)?;
        let after_text = decoder.string(MAX_KEY)?;
        let has_after = flag(decoder.u8()?)?;
        let before_text = decoder.string(MAX_KEY)?;
        let has_before = flag(decoder.u8()?)?;
        let limit = decoder.u64()?;
        let last_text = decoder.string(MAX_KEY)?;
        let has_last = flag(decoder.u8()?)?;
        let pages = decoder.u64()?;
        let rows = decoder.u64()?;
        let complete = flag(decoder.u8()?)?;
        decoder.finish()?;
        Ok(Self {
            database,
            snapshot,
            namespace,
            expression,
            prefix,
            after: has_after.then_some(after_text),
            before: has_before.then_some(before_text),
            limit: limit as usize,
            last: has_last.then_some(last_text),
            pages,
            rows,
            complete,
        })
    }
}

fn flag(value: u8) -> Result<bool> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Error::Input("invalid continuation flag".into())),
    }
}

impl fmt::Display for Continuation {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            output,
            "{TOKEN_PREFIX}:{}@{} pages={} rows={} complete={}",
            hex(&self.database),
            self.snapshot,
            self.pages,
            self.rows,
            self.complete
        )
    }
}
