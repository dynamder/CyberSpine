//! What the VM did with one ruling, kept as data so a terminal, a screen and a
//! test all read the same stream.

use cyberspine_arbiter::{Completion, Operation, TicketId};
use cyberspine_core::exec::InstanceId;
use cyberspine_diag::{Anchor, Cause};

/// The last `Unfinished` round of a ticket, as the stderr line quotes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundTrace {
    pub source: Box<str>,
    pub note: Box<str>,
}

/// One observation from the in-flight table. Rounds carry the operations they
/// applied so a caller can show what the arbiter did, not just what it said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    Interrupt {
        ticket: TicketId,
        instance: InstanceId,
        action: Box<str>,
        pc: usize,
        tick: u64,
        reason: Box<str>,
        /// The source position the debug segment maps `pc` to, resolved against
        /// the image's directory (`docs/asm.md` §8).
        site: Option<Anchor>,
    },
    Round {
        ticket: TicketId,
        tick: u64,
        round: usize,
        source: Box<str>,
        note: Box<str>,
        operations: Vec<Operation>,
    },
    Finished {
        ticket: TicketId,
        tick: u64,
        rounds: usize,
        last: Option<RoundTrace>,
        note: Box<str>,
        operations: Vec<Operation>,
        completion: Completion,
    },
    Unknown {
        ticket: TicketId,
    },
    /// The arbiter has taken this ticket and will never answer it; the VM
    /// settled it with the fallback.
    Abandoned {
        ticket: TicketId,
    },
    Action {
        ticket: TicketId,
        message: Box<str>,
    },
    Carry {
        ticket: TicketId,
        message: Box<str>,
    },
    Settlement {
        message: Box<str>,
    },
    Failed {
        cause: Cause,
    },
}

impl Report {
    /// Whether this report has nothing to say on stderr.
    ///
    /// A direct `Finished` with no trail and no note is the built-in arbiter's
    /// ordinary answer; printing "finished after 0 rounds" would be noise.
    pub fn is_silent(&self) -> bool {
        matches!(self, Self::Finished { last: None, note, .. } if note.is_empty())
    }
}
