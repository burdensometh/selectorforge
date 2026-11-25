use selectorforge::{Error, Result};
use std::io::BufRead;
use std::path::{Path, PathBuf};

const MAX_LINE: usize = 256 * 1024;
const MAX_ARGUMENTS: usize = 768;

pub struct Lines<R> {
    reader: R,
    label: PathBuf,
    number: usize,
    buffer: Vec<u8>,
}

impl<R: BufRead> Lines<R> {
    pub fn new(reader: R, label: impl AsRef<Path>) -> Self {
        Self { reader, label: label.as_ref().to_owned(), number: 0, buffer: Vec::new() }
    }

    pub fn label(&self) -> &Path {
        &self.label
    }

    pub fn number(&self) -> usize {
        self.number
    }

    pub fn next(&mut self) -> Result<Option<&str>> {
        self.buffer.clear();
        let mut oversized = false;
        loop {
            let chunk = self.reader.fill_buf().map_err(|error| Error::io("read input", &self.label, error))?;
            if chunk.is_empty() {
                if self.buffer.is_empty() && !oversized {
                    return Ok(None);
                }
                break;
            }
            let newline = chunk.iter().position(|&byte| byte == b'\n');
            let used = newline.map_or(chunk.len(), |position| position + 1);
            if !oversized {
                if self.buffer.len() + used > MAX_LINE {
                    oversized = true;
                } else {
                    self.buffer.extend_from_slice(&chunk[..used]);
                }
            }
            self.reader.consume(used);
            if newline.is_some() {
                break;
            }
        }
        self.number += 1;
        if oversized {
            return Err(Error::Limit(format!(
                "{} line {} exceeds {MAX_LINE} bytes",
                self.label.display(), self.number
            )));
        }
        let line = std::str::from_utf8(&self.buffer).map_err(|_| Error::Input(format!(
            "{} line {} contains invalid UTF-8",
            self.label.display(), self.number
        )))?;
        let line = line.strip_suffix('\n').unwrap_or(line);
        Ok(Some(line.strip_suffix('\r').unwrap_or(line)))
    }
}

pub fn fields(line: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    for field in line.split('\t') {
        if args.len() == MAX_ARGUMENTS {
            return Err(Error::Limit("too many protocol fields".into()));
        }
        args.push(unescape(field)?);
    }
    Ok(args)
}

fn unescape(raw: &str) -> Result<String> {
    if !raw.contains('\\') {
        return Ok(raw.to_owned());
    }

    let mut decoded = String::with_capacity(raw.len());
    let mut input = raw.chars();
    while let Some(character) = input.next() {
        if character != '\\' {
            decoded.push(character);
            continue;
        }
        match input.next() {
            Some('\\') => decoded.push('\\'),
            Some('t') => decoded.push('\t'),
            Some('n') => decoded.push('\n'),
            Some('r') => decoded.push('\r'),
            _ => return Err(Error::Input("invalid tab protocol escape".into())),
        }
    }
    Ok(decoded)
}
