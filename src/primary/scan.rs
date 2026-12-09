use super::row::validate_name;
use super::{Key, MAX_KEY, MAX_PAGE, Primary, Version};
use crate::{Error, Result, Sequence};
use std::collections::btree_map;
use std::ops::Bound;

#[derive(Clone, Debug)]
pub struct KeyWindow {
    namespace: String,
    prefix: String,
    after: Option<String>,
    end: Option<String>,
}

impl KeyWindow {
    pub fn new(namespace: &str) -> Result<Self> {
        validate_name("namespace", namespace, MAX_KEY)?;
        Ok(Self {
            namespace: namespace.to_owned(),
            prefix: String::new(),
            after: None,
            end: None,
        })
    }

    pub fn prefix(mut self, prefix: &str) -> Result<Self> {
        if !prefix.is_empty() {
            validate_name("key prefix", prefix, MAX_KEY)?;
        }
        self.prefix = prefix.to_owned();
        Ok(self)
    }

    pub fn after(mut self, id: &str) -> Result<Self> {
        validate_name("after key", id, MAX_KEY)?;
        self.after = Some(id.to_owned());
        Ok(self)
    }

    pub fn before(mut self, id: &str) -> Result<Self> {
        validate_name("before key", id, MAX_KEY)?;
        self.end = Some(id.to_owned());
        Ok(self)
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn key_prefix(&self) -> &str {
        &self.prefix
    }

    pub fn after_key(&self) -> Option<&str> {
        self.after.as_deref()
    }

    pub fn before_key(&self) -> Option<&str> {
        self.end.as_deref()
    }

    pub fn contains(&self, key: &Key) -> bool {
        key.namespace() == self.namespace
            && key.id().starts_with(&self.prefix)
            && self.after.as_deref().is_none_or(|after| key.id() > after)
            && self.end.as_deref().is_none_or(|end| key.id() < end)
    }

    fn lower(&self) -> Bound<Key> {
        if let Some(after) = &self.after {
            if after >= &self.prefix {
                return Bound::Excluded(Key::new(&self.namespace, after).expect("validated key"));
            }
        }
        if self.prefix.is_empty() {
            Bound::Included(Key::lower(&self.namespace))
        } else {
            Bound::Included(Key::new(&self.namespace, &self.prefix).expect("validated prefix"))
        }
    }
}

#[derive(Debug)]
pub struct PrimaryPage<'a> {
    pub rows: Vec<&'a Version>,
    pub more: bool,
}

pub struct PrimaryScan<'a> {
    range: btree_map::Range<'a, Key, Vec<Version>>,
    window: KeyWindow,
    seq: Sequence,
    exhausted: bool,
}

impl Primary {
    pub fn scan(&self, window: &KeyWindow, seq: Sequence) -> PrimaryScan<'_> {
        PrimaryScan {
            range: self.range(window.lower()),
            window: window.clone(),
            seq,
            exhausted: false,
        }
    }

    pub fn page(&self, window: &KeyWindow, seq: Sequence, limit: usize) -> Result<PrimaryPage<'_>> {
        check_page_size(limit)?;
        let mut scan = self.scan(window, seq);
        let rows = scan.by_ref().map(|(_, version)| version).take(limit).collect();
        Ok(PrimaryPage { rows, more: scan.next().is_some() })
    }
}

pub(crate) fn check_page_size(limit: usize) -> Result<()> {
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(Error::Input(format!("page size must be between 1 and {MAX_PAGE}")));
    }
    Ok(())
}

impl<'a> Iterator for PrimaryScan<'a> {
    type Item = (&'a Key, &'a Version);

    fn next(&mut self) -> Option<Self::Item> {
        if self.exhausted {
            return None;
        }
        for (key, history) in self.range.by_ref() {
            if !self.window.contains(key) {
                self.exhausted = true;
                return None;
            }
            if let Some(version) = Primary::at_in(history, self.seq) {
                if version.present() {
                    return Some((key, version));
                }
            }
        }
        self.exhausted = true;
        None
    }
}
