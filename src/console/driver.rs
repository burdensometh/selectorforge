use super::args::{Command, Invocation, ReadCommand, Stop};
use super::json::Json;
use super::{ingest, render, session};
use selectorforge::primary::Batch;
use selectorforge::recovery::{Database, Maintenance, ReadView, StopPoint};
use selectorforge::{Error, Result, Sequence};
use std::io::{self, Read, Write};
use std::path::Path;

pub fn run(invocation: Invocation, out: &mut impl Write) -> Result<()> {
    let database = Database::open(invocation.root);
    if matches!(&invocation.command, Command::Serve) {
        return session::run(&database, io::stdin().lock(), out);
    }
    execute(&database, invocation.command, None, invocation.stop)?
        .write_line(out)
        .map_err(output_error)
}

pub fn execute(
    database: &Database,
    command: Command,
    base: Option<&ReadView>,
    stop: Option<Stop>,
) -> Result<Json> {
    let observer = |point| observe(stop, point);
    match command {
        Command::Help => Ok(render::help()),
        Command::Init => {
            Database::initialize(database.root())?;
            Ok(render::response("init", [("initialized", true.into())]))
        }
        Command::Serve => Err(Error::Input("cannot start a nested session".into())),
        Command::Write(operation) => {
            let mut batch = Batch::default();
            batch.add(operation)?;
            let receipt = database.commit_observed(&batch, observer)?;
            commit_reply(database, receipt)
        }
        Command::Apply(path) => {
            if path == Path::new("-") && matches!(stop, Some(Stop::Pause(_))) {
                return Err(Error::Input("pause requires stdin for the gate; use a batch file".into()));
            }
            let batch = ingest::load(&path)?;
            let receipt = database.commit_observed(&batch, observer)?;
            commit_reply(database, receipt)
        }
        Command::Maintain(action) => {
            let result = database.maintain_observed(action, observer)?;
            let kind = match action {
                Maintenance::Flush => "flush",
                Maintenance::Compact => "compact",
            };
            Ok(render::manifest(kind, &result))
        }
        Command::Trim => {
            let removed = database.trim_tail()?;
            Ok(render::response("trim-tail", [("removed_bytes", removed.into())]))
        }
        Command::Files => Ok(render::files("files", database.files()?)),
        Command::Inventory => Ok(render::inventory(database.inventory()?)),
        Command::Collect => Ok(render::files("collect", database.collect()?)),
        Command::Ledger { after, limit } => ledger(database, after, limit),
        Command::Receipt(seq) => {
            let stored = database.receipt(seq)?;
            let Some((transaction, receipt)) = stored else {
                return Err(Error::Unavailable(format!("no sealed receipt at sequence {seq}")));
            };
            Ok(render::response("receipt", [
                ("transaction", render::transaction(&transaction, receipt)),
            ]))
        }
        Command::Read { at, operation } => {
            let view = match base {
                Some(view) => view.clone(),
                None => database.snapshot()?,
            };
            let view = match at {
                Some(sequence) => view.at(sequence)?,
                None => view,
            };
            read(operation, &view)
        }
    }
}

/// Renders the commit receipt from the transaction that was just appended,
/// so the response reports each row's effective baseline and patched
/// attributes without re-reading the archive.
fn commit_reply(
    database: &Database,
    receipt: selectorforge::journal::CommitReceipt,
) -> Result<Json> {
    let stored = database.receipt(receipt.sequence)?;
    match stored {
        Some((transaction, stored)) => Ok(render::commit(stored, &transaction)),
        None => Err(Error::Corrupt(format!("transaction {} is missing after commit", receipt.sequence))),
    }
}

fn read(command: ReadCommand, view: &ReadView) -> Result<Json> {
    let seq = view.sequence();
    match command {
        ReadCommand::Status => Ok(render::status(view)),
        ReadCommand::Get(key) => Ok(render::get(seq, &key, view.get(&key))),
        ReadCommand::History { key, before, limit } => {
            let versions = match before {
                Some(exclusive) => view.history_before(&key, exclusive),
                None => view.history(&key),
            };
            Ok(render::history(seq, &key, versions, limit))
        }
        ReadCommand::Rows { window, limit } => {
            let page = view.rows(&window, limit)?;
            Ok(render::rows(seq, page))
        }
        ReadCommand::Find { query, limit } => Ok(render::page(query.page(view, limit)?)),
        ReadCommand::Count(query) => Ok(render::count(query.count(view)?)),
        ReadCommand::Explain(query) => Ok(render::explain(seq, query.plan(view)?)),
        ReadCommand::Verify => Ok(render::audit(view.audit(16))),
        ReadCommand::Reconcile { namespace, terms } => {
            Ok(render::reconcile(view.reconcile_membership(&namespace, terms, 12)?))
        }
        ReadCommand::Samples { query, first, last, limit } => {
            Ok(render::samples(query.samples(view, first..=last, limit)?))
        }
        ReadCommand::Trace { term, after, limit } => {
            let after = after.as_ref().map(|(key, sequence)| selectorforge::posting::TraceAfter {
                key,
                sequence: *sequence,
            });
            Ok(render::trace(&term, view.index().trace(&term, seq, after, limit)?))
        }
        ReadCommand::Membership(term) => {
            let keys = view.index().membership(&term, seq)?;
            Ok(render::members(seq, &term, keys))
        }
    }
}

fn ledger(database: &Database, after: Sequence, limit: usize) -> Result<Json> {
    let mut entries = Vec::new();
    let mut more = false;
    let archive = database.archived(|transaction, receipt| {
        if receipt.sequence > after {
            if entries.len() < limit {
                entries.push(render::transaction(&transaction, receipt));
            } else {
                more = true;
            }
        }
        Ok(())
    })?;
    let next = more.then(|| after + entries.len() as u64);
    Ok(render::response("ledger", [
        ("head", archive.commits.into()),
        ("confirmed_bytes", archive.valid_bytes.into()),
        ("tail", archive.tail.label().into()),
        ("transactions", Json::Array(entries)),
        ("next_after", next.into()),
    ]))
}

fn observe(mode: Option<Stop>, point: StopPoint) -> Result<()> {
    let (expected, pause) = match mode {
        None => return Ok(()),
        Some(Stop::Exit(expected)) => (expected, false),
        Some(Stop::Pause(expected)) => (expected, true),
    };
    if point != expected {
        return Ok(());
    }

    let stderr = io::stderr();
    {
        let mut stderr = stderr.lock();
        writeln!(stderr, "READY {point} pid={}", std::process::id())
            .and_then(|()| stderr.flush())
            .map_err(|error| Error::io("write stop marker", Path::new("<stderr>"), error))?;
    }
    if !pause {
        std::process::exit(86);
    }
    let mut byte = [0];
    io::stdin().lock().read_exact(&mut byte)
        .map_err(|error| Error::io("read stop release", Path::new("<stdin>"), error))?;
    if byte[0] != b'+' {
        return Err(Error::Input("stop release must be '+'".into()));
    }
    Ok(())
}

pub fn output_error(error: io::Error) -> Error {
    Error::io("write response", Path::new("<stdout>"), error)
}
