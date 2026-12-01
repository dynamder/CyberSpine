//! Values bound to an action's inputs, addressed by name.
//!
//! A value is raw text here: the image owns the type and parses the text when it
//! is loaded (`docs/vm.md` §5). A ruling carries the same map a host builds from
//! `--var`, so "run this action with `slot = 1`" is one load, not a new image.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// A name → raw value map.
///
/// Ordered by name so the same bindings always encode to the same bytes — a
/// decision log is a replay input, and two runs that bind the same values must
/// not differ by map iteration order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Params {
    entries: BTreeMap<Box<str>, Box<str>>,
}

impl Params {
    /// Bind `value` to `name`, returning the value it replaced.
    pub fn insert(
        &mut self,
        name: impl Into<Box<str>>,
        value: impl Into<Box<str>>,
    ) -> Option<Box<str>> {
        self.entries.insert(name.into(), value.into())
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries.get(name).map(AsRef::as_ref)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(AsRef::as_ref)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(name, value)| (&**name, &**value))
    }
}

impl<K: Into<Box<str>>, V: Into<Box<str>>> FromIterator<(K, V)> for Params {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(pairs: I) -> Self {
        let mut params = Self::default();
        for (name, value) in pairs {
            params.insert(name, value);
        }
        params
    }
}
