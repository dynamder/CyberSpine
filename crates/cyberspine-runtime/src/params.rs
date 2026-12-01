//! Host-supplied input values (`cyinevm --var name=value`).
//!
//! The values are raw text: the image owns the type, so parsing happens in
//! [`Image::resolve_inputs`](cyberspine_core::binfmt::input::ImageExt) when the
//! image is loaded. Keeping the map untyped here is what lets one `--var` serve
//! several actions with the same input name.

use std::collections::HashSet;

/// A name → raw value map.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Params {
    entries: Vec<(Box<str>, Box<str>)>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParamsError {
    #[error("the parameter {0:?} is given more than once")]
    Duplicate(Box<str>),
    #[error("the parameter {0:?} has no `=`; use `name=value`")]
    MissingValue(Box<str>),
}

impl Params {
    /// Build a map from `(name, value)` pairs, refusing a repeated name.
    pub fn new(
        pairs: impl IntoIterator<Item = (impl Into<Box<str>>, impl Into<Box<str>>)>,
    ) -> Result<Self, ParamsError> {
        let mut entries: Vec<(Box<str>, Box<str>)> = Vec::new();
        for (name, value) in pairs {
            let name = name.into();
            if entries.iter().any(|(existing, _)| *existing == name) {
                return Err(ParamsError::Duplicate(name));
            }
            entries.push((name, value.into()));
        }
        Ok(Self { entries })
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(existing, _)| &**existing == name)
            .map(|(_, value)| &**value)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(name, _)| &**name)
    }
}

/// Parse one `--var` argument (`name=value`).
pub fn parse(spec: &str) -> Result<(Box<str>, Box<str>), ParamsError> {
    match spec.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name.into(), value.into())),
        _ => Err(ParamsError::MissingValue(spec.into())),
    }
}

/// Which parameter names were consumed by at least one loaded image.
///
/// A name no initial image declares is not an error: an arbiter may load an
/// action that needs it later. The host still reports the leftovers so a typo is
/// visible.
#[derive(Debug, Clone, Default)]
pub struct Consumed(HashSet<Box<str>>);

impl Consumed {
    pub fn record(&mut self, name: &str) {
        self.0.insert(name.into());
    }

    pub fn unused<'a>(&'a self, params: &'a Params) -> impl Iterator<Item = &'a str> {
        params.names().filter(move |name| !self.0.contains(*name))
    }
}
