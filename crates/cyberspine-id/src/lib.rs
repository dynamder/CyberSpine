//! The shared instance handle, used by both the execution core and the plugin
//! boundary.
//!
//! This crate has no dependencies by default. The optional `serde` feature is
//! what the arbiter enables so the same type can cross the wire; the core does
//! not pay for it.

#![no_std]

use core::fmt;

/// A stable handle on a loaded coroutine. Ids are never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct InstanceId(u64);

impl InstanceId {
    /// The id a firmware coroutine gets; it has no host to issue one.
    pub const FIRMWARE: Self = Self(0);

    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
