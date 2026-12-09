use super::args::{Command, number};
use super::driver::{self, output_error};
use super::json::Json;
use super::protocol::{Lines, fields};
use super::render;
use super::walks::Walks;
use selectorforge::recovery::{Database, ReadView};
use selectorforge::{Error, Result};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::Path;

const MAX_PINS: usize = 16;

pub fn run(database: &Database, input: impl BufRead, output: &mut impl Write) -> Result<()> {
    let mut session = Session { database, pins: BTreeMap::new(), current: None, walks: Walks::default() };
    let mut lines = Lines::new(input, "<session>");
    render::response("ready", [("pid", std::process::id().into())])
        .write_line(output).map_err(output_error)?;
    loop {
        let response = match lines.next() {
            Ok(None) => return Ok(()),
            Ok(Some("")) => continue,
            Ok(Some(line)) => match fields(line).and_then(|args| session.command(&args)) {
                Ok(Outcome::Quit) => {
                    render::response("bye", []).write_line(output).map_err(output_error)?;
                    return Ok(());
                }
                Ok(Outcome::Reply(reply)) => reply,
                Err(error) => render::error(&error),
            },
            Err(error @ Error::Io { .. }) => return Err(error),
            Err(error) => render::error(&error),
        };
        response.write_line(output).map_err(output_error)?;
    }
}

enum Outcome {
    Reply(Json),
    Quit,
}

struct Session<'a> {
    database: &'a Database,
    pins: BTreeMap<String, ReadView>,
    current: Option<String>,
    walks: Walks,
}

impl Session<'_> {
    fn command(&mut self, args: &[String]) -> Result<Outcome> {
        let Some((name, args)) = args.split_first() else {
            return Err(Error::Input("empty session command".into()));
        };
        let reply = match name.as_str() {
            "pin" => self.pin(args)?,
            "use" => self.select(args)?,
            "unpin" => self.remove(args)?,
            "pins" if args.is_empty() => self.list(),
            "walk-open" => {
                let view = self.current_view().cloned();
                self.walks.open(args, self.database, view.as_ref())?
            }
            "walk-resume" => self.walks.resume(args, self.database)?,
            "walk-step" => self.walks.step(args, self.database)?,
            "walk-token" => self.walks.token(args, self.database)?,
            "walk-close" => self.walks.close(args)?,
            "walks" if args.is_empty() => self.walks.list(),
            "live" if args.is_empty() => {
                self.current = None;
                render::response("live", [])
            }
            "quit" if args.is_empty() => return Ok(Outcome::Quit),
            _ => {
                let full = std::iter::once(name.clone()).chain(args.iter().cloned()).collect::<Vec<_>>();
                let command = Command::parse(&full)?;
                if matches!(&command, Command::Apply(path) if path == Path::new("-")) {
                    return Err(Error::Input("session apply requires a file explicitly".into()));
                }
                driver::execute(self.database, command, self.current_view(), None)?
            }
        };
        Ok(Outcome::Reply(reply))
    }

    fn current_view(&self) -> Option<&ReadView> {
        self.current.as_ref().and_then(|name| self.pins.get(name))
    }

    fn pin(&mut self, args: &[String]) -> Result<Json> {
        let (name, seq) = match args {
            [name] => (name, None),
            [name, seq] => (name, Some(number(seq, "pin sequence")?)),
            _ => return Err(Error::Input("pin needs a name and optional sequence".into())),
        };
        check_name(name)?;
        if self.pins.contains_key(name) {
            return Err(Error::Conflict(format!("pin {name:?} already exists")));
        }
        if self.pins.len() == MAX_PINS {
            return Err(Error::Limit(format!("session allows up to {MAX_PINS} pins")));
        }
        let view = self.database.snapshot()?;
        let view = match seq {
            Some(seq) => view.at(seq)?,
            None => view,
        };
        let seq = view.sequence();
        self.pins.insert(name.clone(), view);
        self.current = Some(name.clone());
        Ok(render::response("pin", [("name", name.clone().into()), ("sequence", seq.into())]))
    }

    fn select(&mut self, args: &[String]) -> Result<Json> {
        let [name] = args else {
            return Err(Error::Input("use needs one pin name".into()));
        };
        let view = self.pins.get(name).ok_or_else(|| Error::Unavailable(format!("unknown pin {name:?}")))?;
        self.current = Some(name.clone());
        Ok(render::response("use", [
            ("name", name.clone().into()),
            ("sequence", view.sequence().into()),
        ]))
    }

    fn remove(&mut self, args: &[String]) -> Result<Json> {
        let [name] = args else {
            return Err(Error::Input("unpin needs one pin name".into()));
        };
        let view = self.pins.remove(name).ok_or_else(|| Error::Unavailable(format!("unknown pin {name:?}")))?;
        if self.current.as_ref() == Some(name) {
            self.current = None;
        }
        Ok(render::response("unpin", [
            ("name", name.clone().into()),
            ("sequence", view.sequence().into()),
        ]))
    }

    fn list(&self) -> Json {
        let pins = self.pins.iter().map(|(name, view)| Json::object([
            ("name", name.clone().into()),
            ("sequence", view.sequence().into()),
            ("head", view.status().head.into()),
        ]));
        render::response("pins", [
            ("current", self.current.as_deref().into()),
            ("pins", Json::array(pins)),
        ])
    }
}

pub(super) fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
        return Err(Error::Input("pin name must be 1 to 64 bytes without control characters".into()));
    }
    Ok(())
}
