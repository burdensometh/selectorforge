mod engine;
mod expression;
mod parser;
mod plan;
mod slices;
mod walk;

pub use engine::{Count, Page, Query, QueryStats};
pub(crate) use expression::Lookup;
pub use expression::{Expression, MAX_DEPTH, MAX_NODES};
pub use parser::parse;
pub use plan::{Plan, TermWork};
pub use walk::{Walk, WalkPage, WalkState};
pub use slices::{SelectionPoint, SelectionSamples};

#[cfg(test)]
mod tests;
