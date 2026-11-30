//! The shared public handles: runtime instances, interrupt tickets and
//! register numbers.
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

/// The host's name for one interrupt, stable for the life of the ticket.
///
/// An arbiter echoes the ticket it was delivered; the VM rejects one it never
/// issued. The ticket table itself lives inside the VM, not here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct TicketId(u64);

impl TicketId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for TicketId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A register number: `f0..f63` or `i0..i63` (`docs/isa.md` §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(transparent)]
pub struct RegId(u8);

impl RegId {
    pub const ZERO: RegId = RegId(0);

    /// One slot per representable register number.
    pub const COUNT: usize = 64;

    /// The width of the register field in an instruction word (§1.1).
    pub const FIELD_BITS: u32 = 6;

    /// The mask that field is read with.
    pub const FIELD_MASK: u64 = (1 << Self::FIELD_BITS) - 1;

    pub fn new(id: u8) -> Option<Self> {
        (id < Self::COUNT as u8).then_some(RegId(id))
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

const _: () = assert!(RegId::COUNT == 1usize << RegId::FIELD_BITS);
