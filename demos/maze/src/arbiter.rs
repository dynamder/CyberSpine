//! The demo's linked arbiter: an unsigned junction, a back-off, then a turn.
//!
//! Round one silences the asker and loads a one-tick reverse. After a few ticks
//! round two loads the maze again with `turn` bound to 1 or 2, and stops the
//! asker. One image serves both directions: the direction is the load's
//! parameter, not another build.

use std::collections::VecDeque;

use cyberspine_arbiter::{
    Arbiter, Batch, Completion, Decision, InstanceId, InterruptEvent, Operation, Params, Rig,
    Ruling, TicketId,
};

/// How many bumps the probe accumulates before it calls the junction stuck.
///
/// The program's `L_stuck` counts the same number before it raises the interrupt;
/// the arbiter checks it so a `maze.csa` interrupt that is *not* a stuck probe is
/// retired instead of handed a back-off it does not need.
const STUCK_BUMPS: i32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    Left,
    Right,
}

impl Turn {
    fn params(self) -> Params {
        Params::from_iter([(
            "turn",
            match self {
                Self::Left => "1",
                Self::Right => "2",
            },
        )])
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
    fresh: VecDeque<(TicketId, u64, InstanceId)>,
    holding: VecDeque<(TicketId, u64, InstanceId)>,
    retire: VecDeque<(TicketId, InstanceId)>,
    next: Turn,
    bumps: Option<usize>,
}

impl Junction {
    pub fn new() -> Self {
        Self {
            fresh: VecDeque::new(),
            holding: VecDeque::new(),
            retire: VecDeque::new(),
            next: Turn::Left,
            bumps: None,
        }
    }

    fn bumps(&self, event: &InterruptEvent) -> i32 {
        self.bumps
            .and_then(|index| event.sensors.i.get(index).copied())
            .unwrap_or(0)
    }
}

impl Default for Junction {
    fn default() -> Self {
        Self::new()
    }
}

impl Arbiter for Junction {
    fn open(&mut self, rig: Rig) {
        self.bumps = rig
            .sensors_i
            .iter()
            .position(|name| name.as_str() == "bumps");
    }

    fn deliver(&mut self, event: InterruptEvent) {
        let maze = matches!(
            event.action.as_ref(),
            "maze.csa" | "maze_left.csa" | "maze_right.csa"
        );
        if maze && self.bumps(&event) >= STUCK_BUMPS {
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
                        Operation::load("reverse.csa"),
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
                            Operation::load_with("maze.csa", turn.params()),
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

fn finished(note: &str, instance: InstanceId) -> Ruling {
    Ruling {
        source: "junction".into(),
        note: note.into(),
        operations: vec![Operation::Stop { instance }],
        completion: Completion::Finished,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cyberspine_arbiter::{Sensors, TicketId};
    use cyberspine_demo_maze_world::SensorI;

    fn event(bumps: i32) -> InterruptEvent {
        let mut i = vec![0; SensorI::ALL.len()];
        i[SensorI::Bumps.index()] = bumps;
        InterruptEvent {
            ticket: TicketId::new(1),
            instance: InstanceId::new(0),
            pc: 0,
            tick: 7,
            format: "no progress".into(),
            reason: "no progress".into(),
            action: "maze.csa".into(),
            instances: Vec::new(),
            actions: Vec::new(),
            image_hash: [0; 32],
            sensors: Sensors {
                i,
                ..Sensors::default()
            },
        }
    }

    fn opened() -> Junction {
        let mut arbiter = Junction::new();
        arbiter.open(cyberspine_demo_maze_world::rig());
        arbiter
    }

    #[test]
    fn a_stuck_probe_is_answered_with_a_back_off() {
        let mut arbiter = opened();
        arbiter.deliver(event(STUCK_BUMPS));
        assert_eq!(arbiter.fresh.len(), 1, "{:?}", arbiter.retire);
    }

    #[test]
    fn a_maze_interrupt_below_the_probe_is_retired() {
        let mut arbiter = opened();
        arbiter.deliver(event(STUCK_BUMPS - 1));
        assert!(arbiter.fresh.is_empty());
        assert_eq!(arbiter.retire.len(), 1);
    }
}
