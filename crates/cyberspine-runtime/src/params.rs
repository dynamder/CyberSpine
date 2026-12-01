//! Host-supplied input values (`cyinevm --var name=value`).
//!
//! The map itself lives in [`cyberspine_arbiter::Params`]: a ruling binds the
//! same values per load, and a host and an arbiter that disagreed on the shape
//! of a binding would disagree on the ruling. This module adds the host-side
//! pieces — the `--var` spelling and the accounting of which names were used.

use std::collections::HashSet;

pub use cyberspine_arbiter::Params;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParamsError {
    #[error("the parameter {0:?} is given more than once")]
    Duplicate(Box<str>),
    #[error("the parameter {0:?} has no `=`; use `name=value`")]
    MissingValue(Box<str>),
}

/// Parse every `--var` spelling into one map, refusing a repeated name.
///
/// A repeated name is a usage error, not a last-one-wins: the operator meant one
/// of the two values, and guessing which would hide the typo.
pub fn collect<'a>(specs: impl IntoIterator<Item = &'a str>) -> Result<Params, ParamsError> {
    let mut params = Params::default();
    for spec in specs {
        let (name, value) = parse(spec)?;
        if params.insert(name.clone(), value).is_some() {
            return Err(ParamsError::Duplicate(name));
        }
    }
    Ok(params)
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
