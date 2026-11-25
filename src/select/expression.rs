use crate::posting::Term;
use crate::primary::{Fields, Key, MAX_KEY, validate_name};
use crate::{Error, Result};
use std::collections::BTreeSet;
use std::fmt;

pub const MAX_DEPTH: usize = 24;
pub const MAX_NODES: usize = 128;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Expression {
    All,
    Eq { field: String, value: String },
    And(Vec<Expression>),
    Or(Vec<Expression>),
}

impl Expression {
    pub fn eq(field: &str, value: &str) -> Result<Self> {
        Term::new("query", field, value)?;
        Ok(Self::Eq { field: field.to_owned(), value: value.to_owned() })
    }

    pub fn validate(&self) -> Result<()> {
        let mut remaining = MAX_NODES;
        self.validate_inner(1, &mut remaining)
    }

    fn validate_inner(&self, depth: usize, remaining: &mut usize) -> Result<()> {
        if depth > MAX_DEPTH || *remaining == 0 {
            return Err(Error::Limit("selector expression is too complex".into()));
        }
        *remaining -= 1;
        match self {
            Self::All => Ok(()),
            Self::Eq { field, value } => Term::new("query", field, value).map(|_| ()),
            Self::And(children) | Self::Or(children) => {
                if children.len() < 2 {
                    return Err(Error::Input("boolean operators require at least two operands".into()));
                }
                for child in children {
                    child.validate_inner(depth + 1, remaining)?;
                }
                Ok(())
            }
        }
    }

    pub fn matches(&self, fields: &Fields) -> bool {
        match self {
            Self::All => true,
            Self::Eq { field, value } => fields.matches(field, value),
            Self::And(children) => children.iter().all(|child| child.matches(fields)),
            Self::Or(children) => children.iter().any(|child| child.matches(fields)),
        }
    }

    pub fn terms(&self, namespace: &str) -> Result<BTreeSet<Term>> {
        validate_name("namespace", namespace, MAX_KEY)?;
        self.validate()?;
        let mut terms = BTreeSet::new();
        self.append_terms(namespace, &mut terms)?;
        Ok(terms)
    }

    fn append_terms(&self, namespace: &str, terms: &mut BTreeSet<Term>) -> Result<()> {
        match self {
            Self::All => {}
            Self::Eq { field, value } => {
                terms.insert(Term::new(namespace, field, value)?);
            }
            Self::And(children) | Self::Or(children) => {
                for child in children {
                    child.append_terms(namespace, terms)?;
                }
            }
        }
        Ok(())
    }

    pub fn matches_key(&self, namespace: &str, key: &Key, fields: &Fields) -> bool {
        key.namespace() == namespace && self.matches(fields)
    }
}

fn quote(output: &mut fmt::Formatter<'_>, value: &str) -> fmt::Result {
    output.write_str("\"")?;
    for char in value.chars() {
        match char {
            '\\' => output.write_str("\\\\")?,
            '"' => output.write_str("\\\"")?,
            _ => write!(output, "{char}")?,
        }
    }
    output.write_str("\"")
}

impl fmt::Display for Expression {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All => output.write_str("all"),
            Self::Eq { field, value } => {
                output.write_str("(eq ")?;
                quote(output, field)?;
                output.write_str(" ")?;
                quote(output, value)?;
                output.write_str(")")
            }
            Self::And(children) | Self::Or(children) => {
                output.write_str(if matches!(self, Self::And(_)) { "(and" } else { "(or" })?;
                for child in children {
                    write!(output, " {child}")?;
                }
                output.write_str(")")
            }
        }
    }
}
