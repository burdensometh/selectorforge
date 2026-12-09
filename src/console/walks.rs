use super::args::{Command, ReadCommand};
use super::json::Json;
use super::render;
use selectorforge::recovery::{Database, ReadView};
use selectorforge::select::{Continuation, Walk};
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
        self.reserve(name)?;

        let args: Vec<_> = std::iter::once("find".to_owned()).chain(rest.iter().cloned()).collect();
        let Command::Read {
            at,
            operation: ReadCommand::Find { query, selector, check: _, limit, token: None },
        } = Command::parse(&args)?
        else {
            return Err(Error::Input("walk-open needs a selector, not a continuation token".into()));
        };
        let _ = selector;
        let view = match base {
            Some(view) => view.clone(),
            None => database.snapshot()?,
        };
        let view = match at {
            Some(seq) => view.at(seq)?,
            None => view,
        };
        let walk = Walk::new(view, query, limit)?;
        self.install(name, walk, database)
    }

    /// Re-open a walk from a durable token, optionally checking its query.
    pub fn resume(&mut self, args: &[String], database: &Database) -> Result<Json> {
        let name = args.first().ok_or_else(|| Error::Input("walk-resume needs NAME TOKEN".into()))?;
        let token = args.get(1).ok_or_else(|| Error::Input("walk-resume needs a continuation token".into()))?;
        let rest = &args[2..];
        self.reserve(name)?;
        let identity = database.identity()?;
        let continuation = Continuation::decode(token, &identity)?;
        match rest {
            [] => {}
            [namespace, selector] => continuation.expect(namespace, selector)?,
            _ => return Err(Error::Input("walk-resume accepts NAME TOKEN [NS SELECTOR]".into())),
        }
        let view = database.snapshot_at(continuation.snapshot)?;
        let walk = Walk::resume(continuation, view)?;
        self.install(name, walk, database)
    }

    fn reserve(&self, name: &str) -> Result<()> {
        super::session::check_name(name)?;
        if self.cursors.contains_key(name) {
            return Err(Error::Conflict(format!("walk {name:?} already exists")));
        }
        if self.cursors.len() >= MAX_WALKS {
            return Err(Error::Limit(format!("session allows up to {MAX_WALKS} walks")));
        }
        Ok(())
    }

    fn install(&mut self, name: &str, walk: Walk, database: &Database) -> Result<Json> {
        let identity = database.identity()?;
        let continuation = walk.continuation(&identity)?;
        let token = continuation.encode(&identity)?;
        let state = render::walk_state(&walk.state());
        self.cursors.insert(name.to_owned(), walk);
        Ok(render::response("walk-open", [
            ("name", name.into()),
            ("token", token.into()),
            ("walk", state),
        ]))
    }

    pub fn step(&mut self, args: &[String], database: &Database) -> Result<Json> {
        let name = name(args)?;
        let walk = self.cursors.get_mut(name)
            .ok_or_else(|| Error::Unavailable(format!("unknown walk {name:?}")))?;
        let page = walk.step()?;
        let identity = database.identity()?;
        let next = walk.continuation(&identity)?;
        let token = next.encode(&identity)?;
        Ok(render::walk_page(name, &token, page))
    }

    pub fn token(&self, args: &[String], database: &Database) -> Result<Json> {
        let name = name(args)?;
        let walk = self.cursors.get(name)
            .ok_or_else(|| Error::Unavailable(format!("unknown walk {name:?}")))?;
        let identity = database.identity()?;
        let continuation = walk.continuation(&identity)?;
        let token = continuation.encode(&identity)?;
        Ok(render::response("walk-token", [
            ("name", name.into()),
            ("token", token.into()),
            ("walk", render::walk_state(&walk.state())),
        ]))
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
