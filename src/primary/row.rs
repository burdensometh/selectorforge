use super::{MAX_BODY, MAX_FIELD, MAX_FIELDS, MAX_KEY, MAX_TERMS, MAX_VALUE};
use crate::{Error, Result, Sequence};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Key {
    namespace: String,
    id: String,
}

impl Key {
    pub fn new(namespace: impl Into<String>, id: impl Into<String>) -> Result<Self> {
        let namespace = namespace.into();
        let id = id.into();
        validate_name("namespace", &namespace, MAX_KEY)?;
        validate_name("row id", &id, MAX_KEY)?;
        Ok(Self { namespace, id })
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub(super) fn lower(namespace: &str) -> Self {
        Self {
            namespace: namespace.to_owned(),
            id: String::new(),
        }
    }
}

impl fmt::Display for Key {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(output, "{}/{}", self.namespace, self.id)
    }
}

pub(crate) fn validate_name(label: &str, name: &str, max: usize) -> Result<()> {
    if name.is_empty() {
        return Err(Error::Input(format!("{label} is empty")));
    }
    if name.len() > max {
        return Err(Error::Limit(format!("{label} exceeds {max} bytes")));
    }
    if name.chars().any(char::is_control) {
        return Err(Error::Input(format!("{label} contains a control character")));
    }
    Ok(())
}

pub(crate) fn validate_value(value: &str) -> Result<()> {
    if value.len() > MAX_VALUE {
        return Err(Error::Limit(format!("attribute value exceeds {MAX_VALUE} bytes")));
    }
    if value.chars().any(char::is_control) {
        return Err(Error::Input("attribute value contains a control character".into()));
    }
    Ok(())
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Fields(BTreeMap<String, BTreeSet<String>>);

impl Fields {
    pub fn from_pairs<I>(pairs: I) -> Result<Self>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let mut fields = BTreeMap::<String, BTreeSet<String>>::new();
        let mut terms = 0;
        for (name, value) in pairs {
            validate_name("attribute name", &name, MAX_FIELD)?;
            validate_value(&value)?;
            if fields.entry(name).or_default().insert(value) {
                terms += 1;
            }
            if fields.len() > MAX_FIELDS || terms > MAX_TERMS {
                return Err(Error::Limit("too many fields or distinct attribute values".into()));
            }
        }
        Ok(Self(fields))
    }

    pub fn get(&self, name: &str) -> Option<&BTreeSet<String>> {
        self.0.get(name)
    }

    pub fn matches(&self, name: &str, value: &str) -> bool {
        self.get(name).is_some_and(|values| values.contains(value))
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &BTreeSet<String>)> {
        self.0.iter().map(|(name, values)| (name.as_str(), values))
    }

    pub fn terms(&self) -> impl Iterator<Item = (&str, &str)> {
        self.iter().flat_map(|(name, values)| {
            values.iter().map(move |value| (name, value.as_str()))
        })
    }

    pub fn term_count(&self) -> usize {
        self.0.values().map(BTreeSet::len).sum()
    }

    pub fn field_count(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Replaces each named attribute's entire value set with the supplied
    /// values, leaving every other attribute untouched.
    pub(crate) fn replaced(&self, updates: &Fields) -> Fields {
        let mut fields = self.clone();
        for (name, values) in updates.iter() {
            fields.0.insert(name.to_owned(), values.clone());
        }
        fields
    }

    pub(crate) fn within_limits(&self) -> Result<()> {
        if self.field_count() > MAX_FIELDS || self.term_count() > MAX_TERMS {
            return Err(Error::Limit("too many fields or distinct attribute values".into()));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Row {
    pub key: Key,
    pub fields: Fields,
    pub body: String,
}

impl Row {
    pub fn new(key: Key, fields: Fields, body: impl Into<String>) -> Result<Self> {
        let body = body.into();
        if body.len() > MAX_BODY {
            return Err(Error::Limit(format!("row body exceeds {MAX_BODY} bytes")));
        }
        Ok(Self { key, fields, body })
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.body.len() > MAX_BODY {
            return Err(Error::Limit(format!("row body exceeds {MAX_BODY} bytes")));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Version {
    pub seq: Sequence,
    pub row: Option<Row>,
}

impl Version {
    pub fn present(&self) -> bool {
        self.row.is_some()
    }
}
