use super::ingest;
use selectorforge::posting::Term;
use selectorforge::primary::{Key, KeyWindow, MAX_PAGE, Operation};
use selectorforge::recovery::{Maintenance, StopPoint};
use selectorforge::select::{Expression, FacetQuery, FacetRequest, Query, parse};
use selectorforge::{Error, Result, Sequence};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::PathBuf;

const DEFAULT_PAGE: usize = 100;

pub struct Invocation {
    pub root: PathBuf,
    pub stop: Option<Stop>,
    pub command: Command,
}

#[derive(Clone, Copy)]
pub enum Stop {
    Exit(StopPoint),
    Pause(StopPoint),
}

pub enum Command {
    Help,
    Init,
    Serve,
    Write(Operation),
    Apply(PathBuf),
    Maintain(Maintenance),
    Trim,
    Files,
    Inventory,
    Collect,
    Ledger { after: Sequence, limit: usize },
    Receipt(Sequence),
    Read { at: Option<Sequence>, operation: ReadCommand },
}

pub enum ReadCommand {
    Status,
    Get(Key),
    History { key: Key, before: Option<Sequence>, limit: usize },
    Rows { window: KeyWindow, limit: usize },
    Find { query: Query, limit: usize },
    Count(Query),
    Explain(Query),
    Membership(Term),
    Trace { term: Term, after: Option<(Key, Sequence)>, limit: usize },
    Verify,
    Reconcile { namespace: String, terms: Vec<Term> },
    Samples { query: Query, first: Sequence, last: Sequence, limit: usize },
    Facets(FacetQuery),
}

impl Invocation {
    pub fn parse(args: impl Iterator<Item = OsString>) -> Result<Self> {
        let args = args.map(|arg| {
            arg.into_string().map_err(|_| Error::Input("arguments must be UTF-8".into()))
        }).collect::<Result<Vec<_>>>()?;
        let mut root = None;
        let mut stop = None;
        let mut args = args.as_slice();
        while let [option, rest @ ..] = args {
            match option.as_str() {
                "--db" => {
                    let (path, tail) = value(rest, "--db")?;
                    if root.replace(PathBuf::from(path)).is_some() {
                        return Err(Error::Input("repeated --db".into()));
                    }
                    args = tail;
                }
                "--stop" | "--pause" => {
                    let (point, tail) = value(rest, option)?;
                    let point = point.parse()?;
                    let mode = if option == "--pause" { Stop::Pause(point) } else { Stop::Exit(point) };
                    if stop.replace(mode).is_some() {
                        return Err(Error::Input("choose one stop mode".into()));
                    }
                    args = tail;
                }
                _ => break,
            }
        }
        let command = if args.is_empty() {
            Command::Help
        } else {
            Command::parse(args)?
        };
        let root = root.unwrap_or_else(|| PathBuf::from("selector-db"));
        if root.as_os_str().is_empty() {
            return Err(Error::Input("database path is empty".into()));
        }
        let this = Self { root, stop, command };
        this.require_matching_stop()?;
        Ok(this)
    }

    fn require_matching_stop(&self) -> Result<()> {
        use selectorforge::recovery::StopPoint::{Segment, Wal};
        let Some(stop) = self.stop else {
            return Ok(());
        };
        let point = match stop {
            Stop::Exit(point) | Stop::Pause(point) => point,
        };
        match (&self.command, point) {
            (Command::Write(_) | Command::Apply(_), Wal(_))
            | (Command::Maintain(_), Segment(_)) => Ok(()),
            _ => Err(Error::Input(format!("stop point {point} does not belong to this operation"))),
        }
    }
}

impl Command {
    pub fn parse(args: &[String]) -> Result<Self> {
        let Some((command, args)) = args.split_first() else {
            return Err(Error::Input("no command supplied".into()));
        };
        let choice = match command.as_str() {
            "help" | "--help" => only(args, Self::Help)?,
            "init" => only(args, Self::Init)?,
            "serve" => only(args, Self::Serve)?,
            "put" => Self::Write(ingest::put(args)?),
            "delete" => Self::Write(ingest::delete(args)?),
            "apply" => {
                let (path, rest) = value(args, "apply")?;
                only(rest, Self::Apply(PathBuf::from(path)))?
            }
            "flush" => only(args, Self::Maintain(Maintenance::Flush))?,
            "compact" => only(args, Self::Maintain(Maintenance::Compact))?,
            "trim-tail" => only(args, Self::Trim)?,
            "files" => only(args, Self::Files)?,
            "inventory" => only(args, Self::Inventory)?,
            "collect" => only(args, Self::Collect)?,
            "receipt" => {
                let (seq, rest) = value(args, "receipt sequence")?;
                let seq = number(seq, "receipt sequence")?;
                if seq == 0 {
                    return Err(Error::Input("receipt sequence must be positive".into()));
                }
                only(rest, Self::Receipt(seq))?
            }
            "ledger" => {
                let options = ReadOptions::parse(args, &["--after-seq", "--limit"])?;
                Self::Ledger { after: options.after_seq, limit: options.limit }
            }
            "status" | "verify" => {
                let options = ReadOptions::parse(args, &["--at"])?;
                let operation = if command == "status" { ReadCommand::Status } else { ReadCommand::Verify };
                Self::Read { at: options.at, operation }
            }
            "get" | "history" => Self::key(command, args)?,
            "trace" => Self::trace(args)?,
            "reconcile" => Self::reconcile(args)?,
            "facets" => Self::facets(args)?,
            "sample" => Self::sample(args)?,
            "members" => {
                let [namespace, field, attr, rest @ ..] = args else {
                    return Err(Error::Input("members needs namespace, field, and value".into()));
                };
                let options = ReadOptions::parse(rest, &["--at"])?;
                let operation = ReadCommand::Membership(Term::new(namespace, field, attr)?);
                Self::Read { at: options.at, operation }
            }
            "rows" | "find" | "count" | "explain" => Self::select(command, args)?,
            _ => return Err(Error::Input(format!("unknown command {command:?}"))),
        };
        Ok(choice)
    }

    fn key(command: &str, args: &[String]) -> Result<Self> {
        let [namespace, id, rest @ ..] = args else {
            return Err(Error::Input(format!("{command} needs namespace and row id")));
        };
        let key = Key::new(namespace, id)?;
        let (options, operation) = if command == "get" {
            (ReadOptions::parse(rest, &["--at"])?, ReadCommand::Get(key))
        } else {
            let options = ReadOptions::parse(rest, &["--at", "--before-seq", "--limit"])?;
            let operation = ReadCommand::History { key, before: options.before_seq, limit: options.limit };
            (options, operation)
        };
        Ok(Self::Read { at: options.at, operation })
    }

    fn reconcile(args: &[String]) -> Result<Self> {
        let (namespace, rest) = value(args, "reconcile namespace")?;
        let positional = rest.iter().position(|value| value == "--at").unwrap_or(rest.len());
        let (terms, options) = rest.split_at(positional);
        if terms.is_empty() {
            return Err(Error::Input("reconcile requires at least one FIELD=VALUE term".into()));
        }
        let mut parsed = Vec::new();
        for term in terms {
            let (field, attr) = term.split_once('=').ok_or_else(|| Error::Input(format!("invalid term {term:?}")))?;
            parsed.push(Term::new(namespace, field, attr)?);
        }
        let at = ReadOptions::parse(options, &["--at"])?.at;
        Ok(Self::Read { at, operation: ReadCommand::Reconcile { namespace: namespace.to_owned(), terms: parsed } })
    }

    fn facets(args: &[String]) -> Result<Self> {
        let (namespace, rest) = value(args, "facets namespace")?;
        let mut cursor = rest;
        let mut selector = Expression::All;
        // An optional parenthesized selector supplies an arbitrary base filter
        // in addition to the FIELD=VALUE navigation terms.
        if let Some(first) = cursor.first() {
            if first.starts_with('(') {
                let (expression, tail) = value(cursor, "selector expression")?;
                selector = parse(expression)?;
                cursor = tail;
            }
        }

        // A lone "--" separates the active navigation filter (before) from the
        // facet values whose relaxed counts are requested (after). Without the
        // separator the same terms define both the filter and the reported
        // values. Read options may appear on either side and are gathered once.
        let mut filter_terms: Vec<String> = Vec::new();
        let mut facet_terms: Vec<String> = Vec::new();
        let mut option_args: Vec<String> = Vec::new();
        let mut past_separator = false;
        let allowed = ["--at", "--prefix", "--after", "--before"];
        while let Some(token) = cursor.first() {
            if token == "--" {
                if past_separator {
                    return Err(Error::Input("facets accepts a single '--' separator".into()));
                }
                past_separator = true;
                cursor = &cursor[1..];
                continue;
            }
            if token.starts_with("--") {
                if !allowed.contains(&token.as_str()) {
                    return Err(Error::Input(format!("unexpected option {token:?}")));
                }
                let (value, tail) = value(&cursor[1..], token)?;
                option_args.push(token.clone());
                option_args.push(value.to_owned());
                cursor = tail;
                continue;
            }
            if past_separator {
                facet_terms.push(token.clone());
            } else {
                filter_terms.push(token.clone());
            }
            cursor = &cursor[1..];
        }
        let options = ReadOptions::parse(&option_args, &allowed)?;
        if !past_separator {
            // No explicit separator: the filter terms are also the reported
            // facet values, covering the current-selection navigation case.
            facet_terms = filter_terms.clone();
        }
        if facet_terms.is_empty() {
            return Err(Error::Input(
                "facets requires at least one FIELD=VALUE facet value".into(),
            ));
        }

        let filter = group_union(parse_terms(&filter_terms)?);
        let base = match (&selector, &filter) {
            (Expression::All, other) => other.clone(),
            (one, Expression::All) => one.clone(),
            (one, other) => Expression::And(vec![one.clone(), other.clone()]),
        };
        base.validate()?;

        // Facet candidate values always include the currently selected values
        // for that attribute, so re-selecting an active value reports the
        // present result count too.
        let mut grouped: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for term in filter_terms.iter().chain(facet_terms.iter()) {
            let (field, attr) = term
                .split_once('=')
                .ok_or_else(|| Error::Input(format!("invalid facet term {term:?}")))?;
            grouped
                .entry(field.to_owned())
                .or_default()
                .insert(attr.to_owned());
        }
        let requests = grouped
            .into_iter()
            .map(|(field, values)| FacetRequest::new(field, values.into_iter().collect()))
            .collect::<Result<Vec<_>>>()?;
        let window = options.window(namespace)?;
        Ok(Self::Read {
            at: options.at,
            operation: ReadCommand::Facets(FacetQuery::new(window, base, requests)?),
        })
    }

    fn sample(args: &[String]) -> Result<Self> {
        let [namespace, expression, start, end, rest @ ..] = args else {
            return Err(Error::Input("sample needs namespace, selector, and two snapshot sequences".into()));
        };
        let options = ReadOptions::parse(rest, &["--limit", "--after", "--before", "--prefix"])?;
        let first = number(start, "first snapshot")?;
        let last = number(end, "last snapshot")?;
        let query = Query::new(options.window(namespace)?, parse(expression)?)?;
        let limit = if rest.iter().any(|option| option == "--limit") { options.limit } else { 32 };
        Ok(Self::Read { at: None, operation: ReadCommand::Samples { query, first, last, limit } })
    }

    fn trace(args: &[String]) -> Result<Self> {
        let [namespace, field, attr, rest @ ..] = args else {
            return Err(Error::Input("trace needs namespace, field, and value".into()));
        };
        let options = ReadOptions::parse(rest, &["--at", "--after", "--after-seq", "--limit"])?;
        let term = Term::new(namespace, field, attr)?;
        let after = match options.after {
            Some(id) if options.after_seq > 0 => Some((Key::new(namespace, id)?, options.after_seq)),
            None if options.after_seq == 0 => None,
            _ => return Err(Error::Input("trace continuation requires --after ID and positive --after-seq".into())),
        };
        Ok(Self::Read { at: options.at, operation: ReadCommand::Trace { term, after, limit: options.limit } })
    }

    fn select(command: &str, args: &[String]) -> Result<Self> {
        let (namespace, rest) = value(args, command)?;
        let (expression, rest) = if command == "rows" {
            (Expression::All, rest)
        } else {
            let (expression, rest) = value(rest, "selector expression")?;
            (parse(expression)?, rest)
        };

        let mut allowed = vec!["--at", "--prefix", "--after", "--before"];
        if matches!(command, "find" | "rows") {
            allowed.push("--limit");
        }
        let options = ReadOptions::parse(rest, &allowed)?;
        let window = options.window(namespace)?;
        let operation = match command {
            "rows" => ReadCommand::Rows { window, limit: options.limit },
            "find" => ReadCommand::Find { query: Query::new(window, expression)?, limit: options.limit },
            "count" => ReadCommand::Count(Query::new(window, expression)?),
            "explain" => ReadCommand::Explain(Query::new(window, expression)?),
            _ => unreachable!("select dispatch"),
        };
        Ok(Self::Read { at: options.at, operation })
    }
}

struct ReadOptions<'a> {
    at: Option<Sequence>,
    after: Option<&'a str>,
    before: Option<&'a str>,
    prefix: Option<&'a str>,
    after_seq: Sequence,
    before_seq: Option<Sequence>,
    limit: usize,
}

impl<'a> ReadOptions<'a> {
    fn parse(mut args: &'a [String], allowed: &[&str]) -> Result<Self> {
        let mut options = Self {
            at: None,
            after: None,
            before: None,
            prefix: None,
            after_seq: 0,
            before_seq: None,
            limit: DEFAULT_PAGE,
        };
        let mut used = Vec::new();
        while let Some((option, rest)) = args.split_first() {
            let name = option.as_str();
            if !allowed.contains(&name) {
                return Err(Error::Input(format!("unexpected option {name:?}")));
            }
            if used.contains(&name) {
                return Err(Error::Input(format!("repeated option {name}")));
            }
            let (value, tail) = value(rest, name)?;
            used.push(name);
            args = tail;
            match name {
                "--at" => options.at = Some(number(value, "snapshot sequence")?),
                "--after-seq" => options.after_seq = number(value, "after sequence")?,
                "--before-seq" => options.before_seq = Some(number(value, "before sequence")?),
                "--after" => options.after = Some(value),
                "--before" => options.before = Some(value),
                "--prefix" => options.prefix = Some(value),
                "--limit" => options.limit = limit(value)?,
                _ => unreachable!("read option dispatch"),
            }
        }
        Ok(options)
    }

    fn window(&self, namespace: &str) -> Result<KeyWindow> {
        let mut window = KeyWindow::new(namespace)?;
        if let Some(prefix) = self.prefix {
            window = window.prefix(prefix)?;
        }
        if let Some(after) = self.after {
            window = window.after(after)?;
        }
        if let Some(before) = self.before {
            window = window.before(before)?;
        }
        Ok(window)
    }
}

pub fn number(content: &str, label: &str) -> Result<u64> {
    if content.is_empty() || !content.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Error::Input(format!("invalid {label} {content:?}")));
    }
    content.parse().map_err(|_| Error::Input(format!("invalid {label} {content:?}")))
}

fn limit(content: &str) -> Result<usize> {
    let value = number(content, "limit")?;
    if !(1..=MAX_PAGE as u64).contains(&value) {
        return Err(Error::Input(format!("limit must be between 1 and {MAX_PAGE}")));
    }
    Ok(value as usize)
}

fn value<'a>(args: &'a [String], option: &str) -> Result<(&'a str, &'a [String])> {
    args.split_first().map(|(value, tail)| (value.as_str(), tail))
        .ok_or_else(|| Error::Input(format!("missing argument for {option}")))
}

fn only<T>(args: &[String], command: T) -> Result<T> {
    if args.is_empty() {
        Ok(command)
    } else {
        Err(Error::Input(format!("unexpected argument {:?}", args[0])))
    }
}

/// Builds a navigation filter from equality terms: repeated values of the
/// same attribute form a union (OR), while distinct attributes intersect
/// (AND), matching the facet counting semantics.
fn group_union(terms: Vec<Expression>) -> Expression {
    let mut by_field: BTreeMap<String, Vec<Expression>> = BTreeMap::new();
    for term in terms {
        if let Expression::Eq { field, value } = term {
            by_field
                .entry(field.clone())
                .or_default()
                .push(Expression::Eq { field, value });
        }
    }
    let groups: Vec<Expression> = by_field
        .into_values()
        .map(|values| match values.len() {
            1 => values.into_iter().next().expect("one equality term"),
            _ => Expression::Or(values),
        })
        .collect();
    match groups.len() {
        0 => Expression::All,
        1 => groups.into_iter().next().expect("one group"),
        _ => Expression::And(groups),
    }
}

/// Parses FIELD=VALUE navigation arguments into equality expressions.
fn parse_terms(terms: &[String]) -> Result<Vec<Expression>> {
    terms
        .iter()
        .map(|term| {
            let (field, value) = term
                .split_once('=')
                .ok_or_else(|| Error::Input(format!("invalid facet term {term:?}")))?;
            Ok(Expression::Eq {
                field: field.to_owned(),
                value: value.to_owned(),
            })
        })
        .collect()
}
