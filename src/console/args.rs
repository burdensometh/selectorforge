use super::ingest;
use selectorforge::posting::Term;
use selectorforge::primary::{Key, KeyWindow, MAX_PAGE, Operation};
use selectorforge::recovery::{Maintenance, StopPoint};
use selectorforge::select::{Expression, Query, parse};
use selectorforge::{Error, Result, Sequence};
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
    WalkOpen { at: Option<Sequence>, query: Query, limit: usize },
    WalkStep { token: String, expected: Option<(String, String)> },
}

pub enum ReadCommand {
    Status,
    Get(Key),
    History { key: Key, before: Option<Sequence>, limit: usize },
    Rows { window: KeyWindow, limit: usize },
    Find { query: Query, selector: Option<String>, check: Option<(String, String)>, limit: usize, token: Option<String> },
    Count(Query),
    Explain(Query),
    Membership(Term),
    Trace { term: Term, after: Option<(Key, Sequence)>, limit: usize },
    Verify,
    Reconcile { namespace: String, terms: Vec<Term> },
    Samples { query: Query, first: Sequence, last: Sequence, limit: usize },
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
            "walk-open" => Self::walk_open(args)?,
            "walk-step" => Self::walk_step(args)?,
            _ => return Err(Error::Input(format!("unknown command {command:?}"))),
        };
        Ok(choice)
    }

    fn walk_open(args: &[String]) -> Result<Self> {
        let (namespace, rest) = value(args, "walk-open namespace")?;
        let (expression, rest) = value(rest, "walk-open selector")?;
        let options = ReadOptions::parse(rest, &["--at", "--prefix", "--after", "--before", "--limit"])?;
        let query = Query::new(options.window(namespace)?, parse(expression)?)?;
        Ok(Self::WalkOpen { at: options.at, query, limit: options.limit })
    }

    fn walk_step(args: &[String]) -> Result<Self> {
        let (token, rest) = value(args, "walk-step continuation")?;
        let expected = match rest {
            [] => None,
            [namespace, selector] => Some((namespace.clone(), selector.clone())),
            _ => return Err(Error::Input("walk-step accepts TOKEN [NS SELECTOR]".into())),
        };
        Ok(Self::WalkStep { token: token.to_owned(), expected })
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
        if command == "find" {
            if let Some(rest) = args.strip_prefix(&["--token".to_owned()][..]) {
                return Self::find_resume(rest);
            }
        }
        let (namespace, rest) = value(args, command)?;
        let (expression_source, rest) = if command == "rows" {
            ("all", rest)
        } else {
            value(rest, "selector expression")?
        };
        let expression = if command == "rows" { Expression::All } else { parse(expression_source)? };

        let mut allowed = vec!["--at", "--prefix", "--after", "--before"];
        if matches!(command, "find" | "rows") {
            allowed.push("--limit");
        }
        if command == "find" {
            allowed.push("--token");
        }
        let options = ReadOptions::parse(rest, &allowed)?;
        if command == "find" && options.token.is_some() {
            // A continuation carries its own view, window and page size. The
            // caller may only restate the namespace and selector, and those
            // must match; any other window option is refused rather than
            // silently ignored.
            if options.after.is_some()
                || options.before.is_some()
                || options.prefix.is_some()
                || options.at.is_some()
                || rest.iter().any(|option| option == "--limit")
            {
                return Err(Error::Input(
                    "continue a find with --token and its namespace/selector only".into(),
                ));
            }
        }
        let window = options.window(namespace)?;
        let operation = match command {
            "rows" => ReadCommand::Rows { window, limit: options.limit },
            "find" => ReadCommand::Find {
                query: Query::new(window, expression)?,
                selector: Some(expression_source.to_owned()),
                check: Some((namespace.to_owned(), expression_source.to_owned())),
                limit: options.limit,
                token: options.token.map(str::to_owned),
            },
            "count" => ReadCommand::Count(Query::new(window, expression)?),
            "explain" => ReadCommand::Explain(Query::new(window, expression)?),
            _ => unreachable!("select dispatch"),
        };
        Ok(Self::Read { at: options.at, operation })
    }

    fn find_resume(rest: &[String]) -> Result<Self> {
        let (token, tail) = value(rest, "--token")?;
        // The only thing a caller may add is a namespace/selector pair to
        // check against the credential; anything else is refused.
        let check = match tail {
            [] => None,
            [namespace, selector] if !namespace.starts_with("--") && !selector.starts_with("--") => {
                Some((namespace.clone(), selector.clone()))
            }
            _ => return Err(Error::Input("find --token accepts TOKEN [NS SELECTOR] only".into())),
        };
        // A token carries the namespace, selector, window and page size; the
        // driver verifies the credential and reconstructs the real query.
        Ok(Self::Read {
            at: None,
            operation: ReadCommand::Find {
                query: Query::new(KeyWindow::new("resume")?, Expression::All)?,
                selector: None,
                check,
                limit: DEFAULT_PAGE,
                token: Some(token.to_owned()),
            },
        })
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
    token: Option<&'a str>,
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
            token: None,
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
                "--token" => options.token = Some(value),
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
