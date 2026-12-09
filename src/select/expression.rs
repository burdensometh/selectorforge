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
    Prefix { field: String, value: String },
    And(Vec<Expression>),
    Or(Vec<Expression>),
}

/// One indexed lookup a selector needs from the posting index.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Lookup {
    /// Every posting whose term is exactly the anchor term.
    Exact(Term),
    /// Every posting whose term shares the same namespace and field and whose
    /// value begins with the anchor value's UTF-8 bytes.
    Prefix(Term),
}

impl Lookup {
    pub fn anchor(&self) -> &Term {
        match self {
            Self::Exact(term) | Self::Prefix(term) => term,
        }
    }

    pub fn is_prefix(&self) -> bool {
        matches!(self, Self::Prefix(_))
    }
}

impl Expression {
    pub fn eq(field: &str, value: &str) -> Result<Self> {
        Term::new("query", field, value)?;
        Ok(Self::Eq { field: field.to_owned(), value: value.to_owned() })
    }

    pub fn prefix(field: &str, value: &str) -> Result<Self> {
        Term::new("query", field, value)?;
        Ok(Self::Prefix { field: field.to_owned(), value: value.to_owned() })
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
            Self::Eq { field, value } | Self::Prefix { field, value } => {
                Term::new("query", field, value).map(|_| ())
            }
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
            Self::Prefix { field, value } => fields
                .get(field)
                .is_some_and(|values| values.iter().any(|candidate| candidate.as_bytes().starts_with(value.as_bytes()))),
            Self::And(children) => children.iter().all(|child| child.matches(fields)),
            Self::Or(children) => children.iter().any(|child| child.matches(fields)),
        }
    }

    /// The distinct indexed lookups the selector relies on, in term order so
    /// repeated subexpressions resolve through the same cached candidate set.
    pub(crate) fn lookups(&self, namespace: &str) -> Result<BTreeSet<Lookup>> {
        validate_name("namespace", namespace, MAX_KEY)?;
        self.validate()?;
        let mut lookups = BTreeSet::new();
        self.append_lookups(namespace, &mut lookups)?;
        Ok(lookups)
    }

    fn append_lookups(&self, namespace: &str, lookups: &mut BTreeSet<Lookup>) -> Result<()> {
        match self {
            Self::All => {}
            Self::Eq { field, value } => {
                lookups.insert(Lookup::Exact(Term::new(namespace, field, value)?));
            }
            Self::Prefix { field, value } => {
                lookups.insert(Lookup::Prefix(Term::new(namespace, field, value)?));
            }
            Self::And(children) | Self::Or(children) => {
                for child in children {
                    child.append_lookups(namespace, lookups)?;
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
            Self::Prefix { field, value } => {
                output.write_str("(prefix ")?;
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
