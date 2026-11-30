//! Tickets, arbiter streams and the effects they ask the VM to apply.
//!
//! `Arbitration` owns the in-flight table and translates a ruling into
//! [`Effect`]s. It never touches a coroutine directly: the VM is the only layer
//! that loads or stops an instance, and the scheduler is the only layer that
//! parks or releases one.

use std::collections::HashMap;

use cyberspine_arbiter::{
    Arbiter, ArbiterError, Batch, Completion, Decision, InstanceId, InstanceView, InterruptEvent,
    Operation, TicketId,
};

use crate::id::IdSource;
use crate::records::DecisionRecord;
use crate::report::Report;
use crate::scheduler::{Parked, Scheduler};

/// What a ticket falls back to when the arbiter cannot decide it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Fallback {
    /// Remove the instance.
    #[default]
    Stop,
    /// Release the instance and let it continue after the `INTR`.
    Continue,
}

/// One round already answered, kept for the final report.
struct Round {
    source: Box<str>,
    note: Box<str>,
}

/// A ticket the arbiter has not finished with.
struct Pending {
    ticket: TicketId,
    instance: InstanceId,
    reason: u32,
    event: InterruptEvent,
    trail: Vec<Round>,
}

/// One effect a ruling asks the VM to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Effect {
    Load {
        ticket: TicketId,
        action: Box<str>,
    },
    Stop {
        ticket: TicketId,
        instance: InstanceId,
    },
    Silence {
        ticket: TicketId,
        instance: InstanceId,
    },
    Restore {
        ticket: TicketId,
        instance: InstanceId,
    },
    Resume {
        ticket: TicketId,
        instance: InstanceId,
        reason: u32,
    },
}

pub(crate) struct Poll {
    pub effects: Vec<Effect>,
    pub reports: Vec<Report>,
    pub decisions: Vec<DecisionRecord>,
}

pub(crate) struct Arbitration {
    arbiter: Option<Box<dyn Arbiter>>,
    pending: HashMap<TicketId, Pending>,
    ticket_ids: IdSource<TicketId>,
    fallback: Fallback,
    failure: Option<ArbiterError>,
}

impl Arbitration {
    pub(crate) fn new(fallback: Fallback) -> Self {
        Self {
            arbiter: None,
            pending: HashMap::new(),
            ticket_ids: IdSource::new(),
            fallback,
            failure: None,
        }
    }

    /// Replace the arbiter and re-deliver every ticket it still owes.
    pub(crate) fn replace(&mut self, arbiter: Box<dyn Arbiter>) {
        self.arbiter = Some(arbiter);
        if let Some(arbiter) = self.arbiter.as_mut() {
            for pending in self.pending.values() {
                arbiter.deliver(pending.event.clone());
            }
        }
    }

    pub(crate) fn take_failure(&mut self) -> Option<ArbiterError> {
        self.failure.take()
    }

    /// Turn one tick's parked instances into tickets, then apply whatever the
    /// arbiter has decided since the last call.
    pub(crate) fn poll(
        &mut self,
        parked: Vec<Parked>,
        scheduler: &Scheduler,
        available_actions: &[Box<str>],
        now: u64,
    ) -> Poll {
        let mut poll = Poll {
            effects: Vec::new(),
            reports: Vec::new(),
            decisions: Vec::new(),
        };

        for parked in parked {
            let ticket = self.ticket_ids.issue();
            let Some(coroutine) = scheduler.coroutine(parked.instance) else {
                continue;
            };
            let action: Box<str> = coroutine.action().into();
            let format: Box<str> = coroutine.image().reason(parked.reason as usize).into();
            let reason = coroutine.render_reason(parked.reason);
            let instances = scheduler
                .coroutines()
                .iter()
                .map(|coroutine| InstanceView {
                    reference: InstanceId::new(coroutine.id().get()),
                    action: coroutine.action().into(),
                    layer: coroutine.layer(),
                })
                .collect();
            let event = InterruptEvent {
                ticket,
                instance: InstanceId::new(parked.instance.get()),
                pc: parked.pc,
                tick: parked.tick,
                format,
                reason: reason.clone(),
                action: action.clone(),
                instances,
                actions: available_actions.to_vec(),
                image_hash: coroutine.image().content_hash(),
            };

            poll.reports.push(Report::Interrupt {
                ticket,
                instance: parked.instance,
                action,
                pc: parked.pc,
                tick: parked.tick,
                reason,
                site: scheduler
                    .source_of(parked.instance, parked.pc)
                    .map(|site| site.resolve(coroutine.action())),
            });
            if let Some(arbiter) = self.arbiter.as_mut() {
                arbiter.deliver(event.clone());
            }
            self.pending.insert(
                ticket,
                Pending {
                    ticket,
                    instance: parked.instance,
                    reason: parked.reason,
                    event,
                    trail: Vec::new(),
                },
            );
        }

        let batch = match self.arbiter.as_mut() {
            Some(arbiter) => arbiter.take(now),
            None => Batch::default(),
        };

        for Decision { ticket, ruling } in batch.decisions {
            let Some(mut pending) = self.pending.remove(&ticket) else {
                poll.reports.push(Report::Unknown { ticket });
                continue;
            };

            let operations = ruling.operations;
            let mut stopped = Vec::new();
            for operation in operations.iter().cloned() {
                match translate(operation, ticket, scheduler) {
                    Ok(effect) => {
                        if let Effect::Stop { instance, .. } = effect {
                            stopped.push(instance);
                        }
                        poll.effects.push(effect);
                    }
                    Err(message) => poll.reports.push(Report::Action { ticket, message }),
                }
            }

            match ruling.completion {
                Completion::Unfinished => {
                    let round = pending.trail.len() + 1;
                    poll.reports.push(Report::Round {
                        ticket,
                        tick: now,
                        round,
                        source: ruling.source.clone(),
                        note: ruling.note.clone(),
                        operations: operations.clone(),
                    });
                    pending.trail.push(Round {
                        source: ruling.source,
                        note: ruling.note,
                    });
                    self.pending.insert(ticket, pending);
                }
                Completion::Finished => {
                    let last = pending.trail.last().map(|round| crate::report::RoundTrace {
                        source: round.source.clone(),
                        note: round.note.clone(),
                    });
                    poll.reports.push(Report::Finished {
                        ticket,
                        tick: now,
                        rounds: pending.trail.len(),
                        last,
                        note: ruling.note,
                        operations: operations.clone(),
                        completion: Completion::Finished,
                    });
                    if !stopped.contains(&pending.instance)
                        && scheduler.is_parked(pending.instance, pending.reason)
                    {
                        poll.effects.push(Effect::Resume {
                            ticket,
                            instance: pending.instance,
                            reason: pending.reason,
                        });
                    }
                    poll.decisions.push(DecisionRecord {
                        ticket,
                        tick: now,
                        operations,
                        completion: Completion::Finished,
                    });
                }
            }
        }

        for ticket in batch.abandoned {
            let Some(pending) = self.pending.remove(&ticket) else {
                continue;
            };
            poll.reports.push(Report::Abandoned { ticket });
            Self::settle(pending, self.fallback, scheduler, now, &mut poll);
        }

        if let Some(error) = batch.failure {
            poll.reports.push(Report::Failed {
                cause: error.cause().clone(),
            });
            let fallback = self.fallback;
            for (_, pending) in self.pending.drain() {
                Self::settle(pending, fallback, scheduler, now, &mut poll);
            }
            self.failure = Some(error);
        }

        poll
    }

    /// Settle one ticket with the fallback, recording the decision.
    fn settle(
        pending: Pending,
        fallback: Fallback,
        scheduler: &Scheduler,
        now: u64,
        poll: &mut Poll,
    ) {
        let stop = fallback == Fallback::Stop && scheduler.coroutine(pending.instance).is_some();
        let operations = if stop {
            vec![Operation::Stop {
                instance: InstanceId::new(pending.instance.get()),
            }]
        } else {
            Vec::new()
        };
        for operation in operations.iter().cloned() {
            match translate(operation, pending.ticket, scheduler) {
                Ok(effect) => poll.effects.push(effect),
                Err(message) => poll.reports.push(Report::Action {
                    ticket: pending.ticket,
                    message,
                }),
            }
        }
        if fallback == Fallback::Continue && scheduler.is_parked(pending.instance, pending.reason) {
            poll.effects.push(Effect::Resume {
                ticket: pending.ticket,
                instance: pending.instance,
                reason: pending.reason,
            });
        }
        poll.decisions.push(DecisionRecord {
            ticket: pending.ticket,
            tick: now,
            operations,
            completion: Completion::Finished,
        });
    }
}

fn translate(
    operation: Operation,
    ticket: TicketId,
    scheduler: &Scheduler,
) -> Result<Effect, Box<str>> {
    match operation {
        Operation::Load { action } => Ok(Effect::Load { ticket, action }),
        Operation::Stop { instance } => id_of(instance, scheduler)
            .map(|instance| Effect::Stop { ticket, instance })
            .ok_or_else(|| format!("unknown instance {instance}").into_boxed_str()),
        Operation::Silence { instance } => id_of(instance, scheduler)
            .map(|instance| Effect::Silence { ticket, instance })
            .ok_or_else(|| format!("unknown instance {instance}").into_boxed_str()),
        Operation::Restore { instance } => id_of(instance, scheduler)
            .map(|instance| Effect::Restore { ticket, instance })
            .ok_or_else(|| format!("unknown instance {instance}").into_boxed_str()),
    }
}

fn id_of(reference: InstanceId, scheduler: &Scheduler) -> Option<InstanceId> {
    scheduler
        .coroutines()
        .iter()
        .find(|coroutine| coroutine.id().get() == reference.get())
        .map(|coroutine| coroutine.id())
}
