//! The arbiter a run consults: a replay, an external spec, or the builtin.

use cyberspine_arbiter::{
    Arbiter, Batch, Decision, InterruptEvent, NoticeSource, Operation, Ruling as ArbiterRuling,
    Vocabulary,
};
use cyberspine_runtime::{ArbiterSlot, Replay};

use crate::error::Error;
use crate::options::{OnInterrupt, Options};

/// The arbiter this run will consult.
pub(crate) fn open_arbiter(
    options: &Options,
    vocabulary: &Vocabulary,
) -> Result<ArbiterSlot, Error> {
    if let Some(path) = &options.replay {
        let replay = Replay::load(path)?;
        let notices: Box<dyn NoticeSource> = Box::new(replay.report());
        return Ok(ArbiterSlot {
            arbiter: Box::new(replay),
            notices: Some(notices),
        });
    }
    match &options.interrupt {
        Some(spec) => Ok(ArbiterSlot {
            arbiter: spec.open(vocabulary)?,
            notices: None,
        }),
        None => Ok(ArbiterSlot {
            arbiter: Box::new(BuiltinArbiter::new(options.on_interrupt)),
            notices: None,
        }),
    }
}

/// The built-in single-round arbiter: every interrupt is finished on the spot.
struct BuiltinArbiter {
    stop: bool,
    queue: Vec<Decision>,
}

impl BuiltinArbiter {
    fn new(policy: OnInterrupt) -> Self {
        Self {
            stop: policy == OnInterrupt::Stop,
            queue: Vec::new(),
        }
    }
}

impl Arbiter for BuiltinArbiter {
    fn deliver(&mut self, event: InterruptEvent) {
        let operations = if self.stop {
            vec![Operation::Stop {
                instance: event.instance,
            }]
        } else {
            Vec::new()
        };
        self.queue.push(Decision {
            ticket: event.ticket,
            ruling: ArbiterRuling::finished(operations),
        });
    }

    fn take(&mut self, _now: u64) -> Batch {
        Batch {
            decisions: core::mem::take(&mut self.queue),
            ..Batch::default()
        }
    }
}
