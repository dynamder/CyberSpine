//! A two-round arbiter that pins the stream contract across a boundary.

use cyberspine_arbiter::{
    Arbiter, ArbiterError, Batch, Decision, InstanceRef, InterruptEvent, Operation, Ruling,
    TicketId,
};

/// The reason text that makes this fixture report a failure instead of ruling.
///
/// A real arbiter dies for its own reasons; a test needs one it can ask for, and
/// the interrupt's reason is the only channel an image has.
pub const FAILING_REASON: &str = "fail";

#[derive(Clone, Copy)]
struct Pending {
    ticket: TicketId,
    instance: InstanceRef,
}

/// Answers every event in two rounds: `Unfinished`, then `Finished`.
///
/// The second round is produced on a later `take`, so a test that only looks at
/// one reply cannot mistake the stream for a single decision.
pub struct Scripted {
    stop: bool,
    fresh: Vec<Pending>,
    answered: Vec<Pending>,
    failing: bool,
}

impl Scripted {
    /// `config` selects the terminal round: `stop`, or anything else for
    /// `continue`.
    pub fn new(config: Option<&str>) -> Self {
        Self {
            stop: config == Some("stop"),
            fresh: Vec::new(),
            answered: Vec::new(),
            failing: false,
        }
    }
}

impl Arbiter for Scripted {
    fn deliver(&mut self, event: InterruptEvent) {
        if event.reason.as_ref() == FAILING_REASON {
            self.failing = true;
            return;
        }
        self.fresh.push(Pending {
            ticket: event.ticket,
            instance: event.instance,
        });
    }

    fn take(&mut self, _now: u64) -> Batch {
        if std::mem::take(&mut self.failing) {
            return Batch {
                decisions: Vec::new(),
                failure: Some(ArbiterError::new("the fixture was told to fail")),
                ..Batch::default()
            };
        }

        let mut decisions = Vec::new();

        for pending in self.answered.drain(..) {
            let operations = if self.stop {
                vec![Operation::Stop {
                    instance: pending.instance,
                }]
            } else {
                Vec::new()
            };
            decisions.push(Decision {
                ticket: pending.ticket,
                ruling: Ruling::finished(operations),
            });
        }

        for pending in self.fresh.drain(..) {
            decisions.push(Decision {
                ticket: pending.ticket,
                ruling: Ruling::unfinished("fixture", "first pass"),
            });
            self.answered.push(pending);
        }

        Batch::from(decisions)
    }
}
