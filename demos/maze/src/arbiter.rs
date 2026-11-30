//! The demo's linked arbiter: an unsigned junction, a back-off, then a turn.
//!
//! Round one silences the asker and loads a one-tick reverse. After a few ticks
//! round two loads a `maze_left` or `maze_right` image and stops the asker. The
//! two images are the same program with a different `turn` initial value, so the
//! arbiter's choice is the direction.

use std::collections::VecDeque;

use cyberspine_arbiter::{
    Arbiter, Batch, Completion, Decision, InstanceRef, InterruptEvent, Operation, Ruling, TicketId,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    Left,
    Right,
}

impl Turn {
    fn action(self) -> &'static str {
        match self {
            Self::Left => "maze_left.csa",
            Self::Right => "maze_right.csa",
        }
    }

    fn note(self) -> &'static str {
        match self {
            Self::Left => "the unsigned junction: turning left",
            Self::Right => "the unsigned junction: turning right",
        }
    }

    fn other(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }
}

/// Backs the asker off, waits, then hands the body to a left/right image.
pub struct Junction {
    fresh: VecDeque<(TicketId, u64, InstanceRef)>,
    holding: VecDeque<(TicketId, u64, InstanceRef)>,
    retire: VecDeque<(TicketId, InstanceRef)>,
    next: Turn,
}

impl Junction {
    pub fn new() -> Self {
        Self {
            fresh: VecDeque::new(),
            holding: VecDeque::new(),
            retire: VecDeque::new(),
            next: Turn::Left,
        }
    }
}

impl Default for Junction {
    fn default() -> Self {
        Self::new()
    }
}

impl Arbiter for Junction {
    fn deliver(&mut self, event: InterruptEvent) {
        if matches!(
            event.action.as_ref(),
            "maze.csa" | "maze_left.csa" | "maze_right.csa"
        ) {
            self.fresh
                .push_back((event.ticket, event.tick, event.instance));
        } else {
            self.retire.push_back((event.ticket, event.instance));
        }
    }

    fn take(&mut self, now: u64) -> Batch {
        let mut decisions = Vec::new();

        for (ticket, instance) in self.retire.drain(..) {
            decisions.push(Decision {
                ticket,
                ruling: finished("not the unsigned junction; stopping", instance),
            });
        }

        for (ticket, tick, instance) in self.fresh.drain(..) {
            decisions.push(Decision {
                ticket,
                ruling: Ruling {
                    source: "junction".into(),
                    note: "the unsigned junction: backing off".into(),
                    operations: vec![
                        Operation::Silence { instance },
                        Operation::Load {
                            action: "reverse.csa".into(),
                        },
                    ],
                    completion: Completion::Unfinished,
                },
            });
            self.holding.push_back((ticket, tick, instance));
        }

        let mut keep = VecDeque::new();
        for (ticket, tick, instance) in self.holding.drain(..) {
            if now > tick + 3 {
                let turn = self.next;
                self.next = turn.other();
                decisions.push(Decision {
                    ticket,
                    ruling: Ruling {
                        source: "junction".into(),
                        note: turn.note().into(),
                        operations: vec![
                            Operation::Load {
                                action: turn.action().into(),
                            },
                            Operation::Stop { instance },
                        ],
                        completion: Completion::Finished,
                    },
                });
            } else {
                keep.push_back((ticket, tick, instance));
            }
        }
        self.holding = keep;

        Batch::from(decisions)
    }
}

fn finished(note: &str, instance: InstanceRef) -> Ruling {
    Ruling {
        source: "junction".into(),
        note: note.into(),
        operations: vec![Operation::Stop { instance }],
        completion: Completion::Finished,
    }
}
