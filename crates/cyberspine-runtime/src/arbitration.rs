//! Tickets, arbiter streams and the effects they ask the VM to apply.
//!
//! `Arbitration` owns the in-flight table and translates a ruling into
//! [`Effect`]s. It never touches a coroutine directly: the VM is the only layer
//! that loads or stops an instance, and the scheduler is the only layer that
//! parks or releases one.

use std::collections::HashMap;

use cyberspine_arbiter::{
    Arbiter, ArbiterError, Batch, Completion, Decision, InstanceId, InstanceView, InterruptEvent,
    Operation, Params, Ruling, Sensors, TicketId,
};

use crate::id::IdSource;
use crate::records::DecisionRecord;
use crate::report::{Report, RoundTrace};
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
        params: Params,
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

#[derive(Default)]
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
        sensors: Option<&Sensors>,
    ) -> Poll {
        let mut poll = Poll::default();
        self.deliver_parked(parked, scheduler, available_actions, sensors, &mut poll);
        let batch = self.take_batch(now);
        self.apply_decisions(batch.decisions, scheduler, now, &mut poll);
        self.apply_abandoned(batch.abandoned, scheduler, now, &mut poll);
        self.apply_failure(batch.failure, scheduler, now, &mut poll);
        poll
    }

    /// Issue one ticket per parked coroutine and hand its event to the arbiter.
    fn deliver_parked(
        &mut self,
        parked: Vec<Parked>,
        scheduler: &Scheduler,
        available_actions: &[Box<str>],
        sensors: Option<&Sensors>,
        poll: &mut Poll,
    ) {
        for parked in parked {
            let Some((event, report)) =
                self.event_for(parked, scheduler, available_actions, sensors)
            else {
                continue;
            };
            if let Some(arbiter) = self.arbiter.as_mut() {
                arbiter.deliver(event.clone());
            }
            poll.reports.push(report);
            self.pending.insert(
                event.ticket,
                Pending {
                    ticket: event.ticket,
                    instance: parked.instance,
                    reason: parked.reason,
                    event,
                    trail: Vec::new(),
                },
            );
        }
    }

    fn event_for(
        &mut self,
        parked: Parked,
        scheduler: &Scheduler,
        available_actions: &[Box<str>],
        sensors: Option<&Sensors>,
    ) -> Option<(InterruptEvent, Report)> {
        let coroutine = scheduler.coroutine(parked.instance)?;
        let ticket = self.ticket_ids.issue();
        let action: Box<str> = coroutine.action().into();
        let format: Box<str> = coroutine.image().reason(parked.reason as usize).into();
        let reason = coroutine.render_reason(parked.reason);
        let instances = scheduler
            .coroutines()
            .iter()
            .map(|coroutine| InstanceView {
                reference: coroutine.id(),
                action: coroutine.action().into(),
                layer: coroutine.layer(),
            })
            .collect();
        let event = InterruptEvent {
            ticket,
            instance: parked.instance,
            pc: parked.pc,
            tick: parked.tick,
            format,
            reason: reason.clone(),
            action: action.clone(),
            instances,
            actions: available_actions.to_vec(),
            image_hash: coroutine.image().content_hash(),
            sensors: sensors
                .cloned()
                .expect("a parked instance always has the tick's snapshot"),
        };
        let report = Report::Interrupt {
            ticket,
            instance: parked.instance,
            action,
            pc: parked.pc,
            tick: parked.tick,
            reason,
            site: scheduler
                .source_of(parked.instance, parked.pc)
                .map(|site| site.resolve(coroutine.action())),
        };
        Some((event, report))
    }

    fn take_batch(&mut self, now: u64) -> Batch {
        match self.arbiter.as_mut() {
            Some(arbiter) => arbiter.take(now),
            None => Batch::default(),
        }
    }

    fn apply_decisions(
        &mut self,
        decisions: Vec<Decision>,
        scheduler: &Scheduler,
        now: u64,
        poll: &mut Poll,
    ) {
        for decision in decisions {
            self.apply_decision(decision, scheduler, now, poll);
        }
    }

    fn apply_decision(
        &mut self,
        decision: Decision,
        scheduler: &Scheduler,
        now: u64,
        poll: &mut Poll,
    ) {
        let Decision { ticket, ruling } = decision;
        let Some(mut pending) = self.pending.remove(&ticket) else {
            poll.reports.push(Report::Unknown { ticket });
            return;
        };

        let Ruling {
            source,
            note,
            operations,
            completion,
        } = ruling;
        let stopped = apply_operations(ticket, &operations, scheduler, poll);
        match completion {
            Completion::Unfinished => {
                record_unfinished(&mut pending, ticket, source, note, operations, now, poll);
                self.pending.insert(ticket, pending);
            }
            Completion::Finished => {
                if !stopped.contains(&pending.instance)
                    && scheduler.is_parked(pending.instance, pending.reason)
                {
                    poll.effects.push(Effect::Resume {
                        ticket,
                        instance: pending.instance,
                        reason: pending.reason,
                    });
                }
                record_finished(&pending, ticket, note, operations, now, poll);
            }
        }
    }

    fn apply_abandoned(
        &mut self,
        abandoned: Vec<TicketId>,
        scheduler: &Scheduler,
        now: u64,
        poll: &mut Poll,
    ) {
        for ticket in abandoned {
            let Some(pending) = self.pending.remove(&ticket) else {
                continue;
            };
            poll.reports.push(Report::Abandoned { ticket });
            Self::settle(pending, self.fallback, scheduler, now, poll);
        }
    }

    fn apply_failure(
        &mut self,
        failure: Option<ArbiterError>,
        scheduler: &Scheduler,
        now: u64,
        poll: &mut Poll,
    ) {
        let Some(error) = failure else {
            return;
        };
        poll.reports.push(Report::Failed {
            cause: error.cause().clone(),
        });
        let fallback = self.fallback;
        for (_, pending) in self.pending.drain() {
            Self::settle(pending, fallback, scheduler, now, poll);
        }
        self.failure = Some(error);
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
                instance: pending.instance,
            }]
        } else {
            Vec::new()
        };
        apply_operations(pending.ticket, &operations, scheduler, poll);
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

fn apply_operations(
    ticket: TicketId,
    operations: &[Operation],
    scheduler: &Scheduler,
    poll: &mut Poll,
) -> Vec<InstanceId> {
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
    stopped
}

fn record_unfinished(
    pending: &mut Pending,
    ticket: TicketId,
    source: Box<str>,
    note: Box<str>,
    operations: Vec<Operation>,
    now: u64,
    poll: &mut Poll,
) {
    let round = pending.trail.len() + 1;
    poll.reports.push(Report::Round {
        ticket,
        tick: now,
        round,
        source: source.clone(),
        note: note.clone(),
        operations,
    });
    pending.trail.push(Round { source, note });
}

fn record_finished(
    pending: &Pending,
    ticket: TicketId,
    note: Box<str>,
    operations: Vec<Operation>,
    now: u64,
    poll: &mut Poll,
) {
    let last = pending.trail.last().map(|round| RoundTrace {
        source: round.source.clone(),
        note: round.note.clone(),
    });
    poll.reports.push(Report::Finished {
        ticket,
        tick: now,
        rounds: pending.trail.len(),
        last,
        note,
        operations: operations.clone(),
        completion: Completion::Finished,
    });
    poll.decisions.push(DecisionRecord {
        ticket,
        tick: now,
        operations,
        completion: Completion::Finished,
    });
}

fn translate(
    operation: Operation,
    ticket: TicketId,
    scheduler: &Scheduler,
) -> Result<Effect, Box<str>> {
    match operation {
        Operation::Load { action, params } => Ok(Effect::Load {
            ticket,
            action,
            params,
        }),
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
        .find(|coroutine| coroutine.id() == reference)
        .map(|coroutine| coroutine.id())
}
