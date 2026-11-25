use super::args::{Command, ReadCommand};
use super::json::Json;
use super::render;
use selectorforge::recovery::{Database, ReadView};
use selectorforge::select::Walk;
use selectorforge::{Error, Result};
use std::collections::BTreeMap;

const MAX_WALKS: usize = 8;

#[derive(Default)]
pub struct Walks {
    cursors: BTreeMap<String, Walk>,
}

impl Walks {
    pub fn open(&mut self, args: &[String], database: &Database, base: Option<&ReadView>) -> Result<Json> {
        let Some((name, rest)) = args.split_first() else {
            return Err(Error::Input("walk-open needs NAME NS SELECTOR".into()));
        };
        super::session::check_name(name)?;
        if self.cursors.contains_key(name) {
            return Err(Error::Conflict(format!("walk {name:?} already exists")));
        }
        if self.cursors.len() >= MAX_WALKS {
            return Err(Error::Limit(format!("session allows up to {MAX_WALKS} walks")));
        }

        let args: Vec<_> = std::iter::once("find".to_owned()).chain(rest.iter().cloned()).collect();
        let Command::Read { at, operation: ReadCommand::Find { query, limit } } = Command::parse(&args)? else {
            unreachable!("find argument parsing");
        };
        let view = match base {
            Some(view) => view.clone(),
            None => database.snapshot()?,
        };
        let view = match at {
            Some(seq) => view.at(seq)?,
            None => view,
        };
        let walk = Walk::new(view, query, limit)?;
        let state = render::walk_state(&walk.state());
        self.cursors.insert(name.clone(), walk);
        Ok(render::response("walk-open", [("name", name.clone().into()), ("walk", state)]))
    }

    pub fn step(&mut self, args: &[String]) -> Result<Json> {
        let name = name(args)?;
        let walk = self.cursors.get_mut(name)
            .ok_or_else(|| Error::Unavailable(format!("unknown walk {name:?}")))?;
        let page = walk.step()?;
        Ok(render::walk_page(name, page))
    }

    pub fn close(&mut self, args: &[String]) -> Result<Json> {
        let name = name(args)?;
        let walk = self.cursors.remove(name)
            .ok_or_else(|| Error::Unavailable(format!("unknown walk {name:?}")))?;
        Ok(render::response("walk-close", [
            ("name", name.into()),
            ("walk", render::walk_state(&walk.state())),
        ]))
    }

    pub fn list(&self) -> Json {
        let walks = self.cursors.iter().map(|(name, walk)| {
            Json::object([("name", name.clone().into()), ("walk", render::walk_state(&walk.state()))])
        });
        render::response("walks", [("walks", Json::array(walks))])
    }
}

fn name(args: &[String]) -> Result<&str> {
    match args {
        [name] => Ok(name),
        _ => Err(Error::Input("walk operation requires one name".into())),
    }
}
