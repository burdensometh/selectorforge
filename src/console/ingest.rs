use super::protocol::{Lines, fields};
use selectorforge::primary::{Batch, Check, Fields, Key, MAX_TERMS, Operation, Row};
use selectorforge::{Error, Result};
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::Path;

const MAX_RAW_TERMS: usize = MAX_TERMS * 2;
const MAX_BATCH_LINES: usize = 8192;

pub fn put(args: &[String]) -> Result<Operation> {
    let [namespace, id, guard, body, terms @ ..] = args else {
        return Err(Error::Input("put needs namespace, id, precondition, and body".into()));
    };
    if terms.len() > MAX_RAW_TERMS {
        return Err(Error::Limit("too many input attribute pairs".into()));
    }
    let key = Key::new(namespace, id)?;
    let check = parse_check(guard)?;
    let mut pairs = Vec::with_capacity(terms.len());
    for term in terms {
        let (field, value) = term.split_once('=').ok_or_else(|| {
            Error::Input(format!("attribute {term:?} must be FIELD=VALUE"))
        })?;
        pairs.push((field.to_owned(), value.to_owned()));
    }
    let fields = Fields::from_pairs(pairs)?;
    let row = Row::new(key, fields, body.clone())?;
    Ok(Operation::Put { row, check })
}

pub fn patch(args: &[String]) -> Result<Operation> {
    let [namespace, id, rest @ ..] = args else {
        return Err(Error::Input("patch needs namespace, id, and at least one FIELD=VALUE".into()));
    };
    let (check, terms) = match rest.split_first() {
        Some((first, tail)) if !first.contains('=') => (parse_check(first)?, tail),
        _ => (Check::Any, rest),
    };
    if terms.is_empty() {
        return Err(Error::Input("patch needs at least one FIELD=VALUE".into()));
    }
    if terms.len() > MAX_RAW_TERMS {
        return Err(Error::Limit("too many input attribute pairs".into()));
    }
    let key = Key::new(namespace, id)?;
    let mut pairs = Vec::with_capacity(terms.len());
    for term in terms {
        let (field, value) = term.split_once('=').ok_or_else(|| {
            Error::Input(format!("attribute {term:?} must be FIELD=VALUE"))
        })?;
        pairs.push((field.to_owned(), value.to_owned()));
    }
    Ok(Operation::Patch { key, fields: Fields::from_pairs(pairs)?, check })
}

pub fn delete(args: &[String]) -> Result<Operation> {
    let [namespace, id, guard] = args else {
        return Err(Error::Input("delete needs namespace, id, and precondition".into()));
    };
    Ok(Operation::Delete { key: Key::new(namespace, id)?, check: parse_check(guard)? })
}

pub fn load(path: &Path) -> Result<Batch> {
    if path == Path::new("-") {
        return parse_batches(io::stdin().lock(), Path::new("<stdin>"));
    }
    let source = File::open(path).map_err(|error| Error::io("open batch input", path, error))?;
    parse_batches(BufReader::new(source), path)
}

fn parse_batches(input: impl BufRead, label: &Path) -> Result<Batch> {
    let mut reader = Lines::new(input, label);
    let mut batch = Batch::default();
    while let Some(line) = reader.next()? {
        let result = if line.is_empty() || line.starts_with('#') {
            Ok(())
        } else {
            extend(&mut batch, line)
        };
        if reader.number() > MAX_BATCH_LINES {
            return Err(Error::Limit(format!("batch input exceeds {MAX_BATCH_LINES} lines")));
        }
        result.map_err(|error| annotate(error, reader.label(), reader.number()))?;
    }
    Ok(batch)
}

fn extend(batch: &mut Batch, line: &str) -> Result<()> {
    let arguments = fields(line)?;
    let Some((name, args)) = arguments.split_first() else {
        return Err(Error::Input("missing transaction operation".into()));
    };
    let operation = match name.as_str() {
        "put" => put(args)?,
        "patch" => patch(args)?,
        "delete" => delete(args)?,
        _ => return Err(Error::Input(format!("unsupported batch operation {name}"))),
    };
    batch.add(operation)
}

fn annotate(error: Error, path: &Path, line: usize) -> Error {
    let message = format!("{} line {line}: {error}", path.display());
    match error {
        Error::Input(_) => Error::Input(message),
        Error::Limit(_) => Error::Limit(message),
        unrelated => unrelated,
    }
}

fn parse_check(value: &str) -> Result<Check> {
    match value {
        "any" => Ok(Check::Any),
        "missing" => Ok(Check::Missing),
        sequence => {
            let number = sequence.strip_prefix('@').ok_or_else(|| {
                Error::Input("precondition must be any, missing, or @SEQUENCE".into())
            })?;
            let seq = super::args::number(number, "precondition sequence")?;
            if seq == 0 {
                return Err(Error::Input("precondition sequence must be positive".into()));
            }
            Ok(Check::At(seq))
        }
    }
}
