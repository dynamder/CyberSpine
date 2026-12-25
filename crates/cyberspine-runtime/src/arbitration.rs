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
use cyberspine_core::exec::Coroutine;

use crate::id::IdSource;
use crate::records::DecisionRecord;
use crate::report::{Report, RoundTrace};
use crate::runtime::{DirectorCommand, DirectorError, DirectorOutcome};
use crate::scheduler::{Parked, Scheduler};

/// Director rulings carry no interrupt ticket. Their synthetic tickets come from
/// the runtime's id source with the top bit set, so they never collide with a
/// delivered ticket and a replayed director record stays recognizable.
pub(crate) const DIRECTOR_TICKET: u64 = 1 << 63;

/// Which director command produced a synthetic ticket.
///
/// The kind rides in the second-highest ticket bit, so a recorded param ruling
/// still knows its image comes from the target instance when it is replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectorKind {
    Switch,
    Param,
}

const DIRECTOR_PARAM: u64 = 1 << 62;

impl DirectorKind {
    pub(crate) fn ticket(self, seq: TicketId) -> TicketId {
        let marker = match self {
            Self::Switch => 0,
            Self::Param => DIRECTOR_PARAM,
        };
        TicketId::new(DIRECTOR_TICKET | marker | seq.get())
    }

    pub(crate) fn of(ticket: TicketId) -> Self {
        if ticket.get() & DIRECTOR_PARAM != 0 {
            Self::Param
        } else {
            Self::Switch
        }
    }
}

pub(crate) fn director_record_ticket(recorded: u64) -> TicketId {
    TicketId::new(DIRECTOR_TICKET | (recorded & !DIRECTOR_TICKET))
}

pub(crate) fn is_director_ticket(ticket: TicketId) -> bool {
    ticket.get() & DIRECTOR_TICKET != 0
}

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

/// How a `Load` effect obtains its image and, for a director switch, which
/// instance its ruling stops afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoadSource {
    Resolve,
    Switch { target: InstanceId },
    Param { target: InstanceId },
}

/// One effect a ruling asks the VM to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Effect {
    Load {
        ticket: TicketId,
        action: Box<str>,
        params: Params,
        source: LoadSource,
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

#[derive(Debug, Clone, Copy)]
pub(crate) struct DirectorStep {
    ticket: TicketId,
    step: usize,
}

pub(crate) struct QueuedEffect {
    pub effect: Effect,
    pub step: Option<DirectorStep>,
}

/// A director ruling's operations while the runtime applies their effects.
///
/// The record is written only once at least one operation took effect, and it
/// carries only the operations that did.
pub(crate) struct DirectorRecord {
    ticket: TicketId,
    tick: u64,
    operations: Vec<Operation>,
    completion: Completion,
    applied: Vec<bool>,
}

impl DirectorRecord {
    fn new(
        ticket: TicketId,
        tick: u64,
        operations: Vec<Operation>,
        completion: Completion,
    ) -> Self {
        let applied = vec![false; operations.len()];
        Self {
            ticket,
            tick,
            operations,
            completion,
            applied,
        }
    }

    pub(crate) fn into_decision(self) -> Option<DecisionRecord> {
        let operations: Vec<Operation> = self
            .operations
            .into_iter()
            .zip(self.applied)
            .filter_map(|(operation, applied)| applied.then_some(operation))
            .collect();
        if operations.is_empty() {
            return None;
        }
        Some(DecisionRecord {
            ticket: self.ticket,
            tick: self.tick,
            operations,
            completion: self.completion,
            director: true,
        })
    }
}

pub(crate) fn mark_director_effect(records: &mut [DirectorRecord], step: Option<DirectorStep>) {
    let Some(step) = step else {
        return;
    };
    let Some(record) = records
        .iter_mut()
        .find(|record| record.ticket == step.ticket)
    else {
        return;
    };
    if let Some(flag) = record.applied.get_mut(step.step) {
        *flag = true;
    }
}

#[derive(Default)]
pub(crate) struct Poll {
    pub effects: Vec<QueuedEffect>,
    pub reports: Vec<Report>,
    pub decisions: Vec<DecisionRecord>,
    pub director: Vec<DirectorSlot>,
    pub director_records: Vec<DirectorRecord>,
    pub replay_failures: Vec<Box<str>>,
    /// Instances a ruling in this poll stops, so no later ruling resumes one.
    pub stopped: Vec<InstanceId>,
}

/// One queued director command's fate, in command order.
pub(crate) enum DirectorSlot {
    Ready(DirectorOutcome),
    Pending {
        ticket: TicketId,
        tick: u64,
        action: Box<str>,
        result: Option<PendingResult>,
    },
}

/// What one director ruling's effects reported back.
pub(crate) enum DirectorResolution {
    Loaded(InstanceId),
    Failed(DirectorError),
}

pub(crate) struct PendingResult {
    instance: Option<InstanceId>,
    failure: Option<DirectorError>,
}

impl DirectorSlot {
    pub(crate) fn resolve(&mut self, resolved: TicketId, resolution: DirectorResolution) {
        let Self::Pending { ticket, result, .. } = self else {
            return;
        };
        if *ticket != resolved {
            return;
        }
        let state = result.get_or_insert_with(|| PendingResult {
            instance: None,
            failure: None,
        });
        match resolution {
            DirectorResolution::Loaded(instance) => {
                if state.failure.is_none() {
                    state.instance = Some(instance);
                }
            }
            DirectorResolution::Failed(error) => {
                if state.failure.is_none() {
                    state.failure = Some(error);
                }
            }
        }
    }

    pub(crate) fn into_outcome(self) -> DirectorOutcome {
        match self {
            Self::Ready(outcome) => outcome,
            Self::Pending {
                ticket,
                tick,
                action,
                result,
            } => match result {
                Some(PendingResult {
                    instance: Some(instance),
                    failure: None,
                }) => DirectorOutcome::Applied {
                    tick,
                    ticket,
                    action,
                    instance,
                },
                Some(PendingResult {
                    failure: Some(error),
                    ..
                }) => DirectorOutcome::Failed { tick, error },
                _ => DirectorOutcome::Failed {
                    tick,
                    error: DirectorError::Unapplied,
                },
            },
        }
    }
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
        director: Option<DirectorCommand>,
    ) -> Poll {
        let mut poll = Poll::default();
        self.deliver_parked(parked, scheduler, available_actions, sensors, &mut poll);
        self.apply_director(director, scheduler, now, &mut poll);
        let batch = self.take_batch(now);
        self.apply_decisions(batch.decisions, scheduler, now, &mut poll);
        self.apply_abandoned(batch.abandoned, scheduler, now, &mut poll);
        self.apply_failure(batch.failure, scheduler, now, &mut poll);
        poll
    }

    fn apply_director(
        &mut self,
        command: Option<DirectorCommand>,
        scheduler: &Scheduler,
        now: u64,
        poll: &mut Poll,
    ) {
        let Some(command) = command else {
            return;
        };
        let plan = match plan_director(command, scheduler) {
            Ok(plan) => plan,
            Err(error) => {
                poll.director
                    .push(DirectorSlot::Ready(DirectorOutcome::Failed {
                        tick: now,
                        error,
                    }));
                return;
            }
        };
        let ticket = plan.kind.ticket(self.ticket_ids.issue());
        let operations = vec![
            Operation::load_with(plan.action.clone(), plan.params.clone()),
            Operation::Stop {
                instance: plan.target,
            },
        ];
        let translation = match translate_director(ticket, plan.kind, &operations, scheduler) {
            Ok(translation) if translation.errors.is_empty() => translation,
            Ok(translation) => {
                let message = match translation.errors.into_iter().next() {
                    Some((_, message)) => message,
                    None => "the director ruling could not be translated".into(),
                };
                fail_live_director(ticket, now, poll, message);
                return;
            }
            Err(message) => {
                fail_live_director(ticket, now, poll, message);
                return;
            }
        };
        queue_director_effects(ticket, translation.effects, poll);
        poll.director_records.push(DirectorRecord::new(
            ticket,
            now,
            operations,
            Completion::Finished,
        ));
        poll.director.push(DirectorSlot::Pending {
            ticket,
            tick: now,
            action: plan.action,
            result: None,
        });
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
        if is_director_ticket(ticket) {
            self.apply_director_decision(ticket, ruling, scheduler, now, poll);
            return;
        }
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
        apply_operations(ticket, &operations, scheduler, poll);
        match completion {
            Completion::Unfinished => {
                record_unfinished(&mut pending, ticket, source, note, operations, now, poll);
                self.pending.insert(ticket, pending);
            }
            Completion::Finished => {
                if !poll.stopped.contains(&pending.instance)
                    && scheduler.is_parked(pending.instance, pending.reason)
                {
                    poll.effects.push(QueuedEffect {
                        effect: Effect::Resume {
                            ticket,
                            instance: pending.instance,
                            reason: pending.reason,
                        },
                        step: None,
                    });
                }
                record_finished(&pending, ticket, note, operations, now, poll);
            }
        }
    }

    fn apply_director_decision(
        &mut self,
        recorded: TicketId,
        ruling: Ruling,
        scheduler: &Scheduler,
        now: u64,
        poll: &mut Poll,
    ) {
        let kind = DirectorKind::of(recorded);
        let consumed = kind.ticket(self.ticket_ids.issue());
        if consumed != recorded {
            let message = format!(
                "the replayed director ruling was recorded at ticket {}, the run expects {}",
                recorded.get(),
                consumed.get()
            )
            .into_boxed_str();
            poll.reports.push(Report::Action {
                ticket: recorded,
                message: message.clone(),
            });
            poll.replay_failures.push(message);
        }
        let Ruling {
            operations,
            completion,
            ..
        } = ruling;
        match translate_director(recorded, kind, &operations, scheduler) {
            Ok(translation) => {
                for (_, message) in translation.errors {
                    poll.reports.push(Report::Action {
                        ticket: recorded,
                        message: message.clone(),
                    });
                    poll.replay_failures.push(message);
                }
                queue_director_effects(recorded, translation.effects, poll);
                poll.director_records
                    .push(DirectorRecord::new(recorded, now, operations, completion));
            }
            Err(message) => {
                poll.reports.push(Report::Action {
                    ticket: recorded,
                    message: message.clone(),
                });
                poll.replay_failures.push(message);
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
        if fallback == Fallback::Continue
            && !poll.stopped.contains(&pending.instance)
            && scheduler.is_parked(pending.instance, pending.reason)
        {
            poll.effects.push(QueuedEffect {
                effect: Effect::Resume {
                    ticket: pending.ticket,
                    instance: pending.instance,
                    reason: pending.reason,
                },
                step: None,
            });
        }
        poll.decisions.push(DecisionRecord {
            ticket: pending.ticket,
            tick: now,
            operations,
            completion: Completion::Finished,
            director: false,
        });
    }
}

fn apply_operations(
    ticket: TicketId,
    operations: &[Operation],
    scheduler: &Scheduler,
    poll: &mut Poll,
) {
    for operation in operations.iter().cloned() {
        match translate(operation, ticket, scheduler) {
            Ok(effect) => {
                if let Effect::Stop { instance, .. } = &effect {
                    poll.stopped.push(*instance);
                }
                poll.effects.push(QueuedEffect { effect, step: None });
            }
            Err(message) => poll.reports.push(Report::Action { ticket, message }),
        }
    }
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
        director: false,
    });
}

struct DirectorTranslation {
    effects: Vec<(usize, Effect)>,
    errors: Vec<(usize, Box<str>)>,
}

fn translate_director(
    ticket: TicketId,
    kind: DirectorKind,
    operations: &[Operation],
    scheduler: &Scheduler,
) -> Result<DirectorTranslation, Box<str>> {
    let stops: Vec<InstanceId> = operations
        .iter()
        .filter_map(|operation| match operation {
            Operation::Stop { instance } => Some(*instance),
            _ => None,
        })
        .collect();
    let stop_target = match stops.as_slice() {
        [target] => Some(*target),
        _ => None,
    };
    let source = match kind {
        DirectorKind::Switch => match stop_target {
            Some(target) => LoadSource::Switch { target },
            None => LoadSource::Resolve,
        },
        DirectorKind::Param => match stop_target {
            Some(target) => LoadSource::Param { target },
            None => {
                return Err(format!(
                    "a recorded param director ruling must stop exactly one instance, found {}",
                    stops.len()
                )
                .into_boxed_str());
            }
        },
    };
    let mut translation = DirectorTranslation {
        effects: Vec::new(),
        errors: Vec::new(),
    };
    for (step, operation) in operations.iter().enumerate() {
        let translated = match operation {
            Operation::Load { action, params } => Ok(Effect::Load {
                ticket,
                action: action.clone(),
                params: params.clone(),
                source,
            }),
            _ => translate(operation.clone(), ticket, scheduler),
        };
        match translated {
            Ok(effect) => translation.effects.push((step, effect)),
            Err(message) => translation.errors.push((step, message)),
        }
    }
    Ok(translation)
}

fn queue_director_effects(ticket: TicketId, effects: Vec<(usize, Effect)>, poll: &mut Poll) {
    for (step, effect) in effects {
        if let Effect::Stop { instance, .. } = &effect {
            poll.stopped.push(*instance);
        }
        poll.effects.push(QueuedEffect {
            effect,
            step: Some(DirectorStep { ticket, step }),
        });
    }
}

fn fail_live_director(ticket: TicketId, now: u64, poll: &mut Poll, message: Box<str>) {
    poll.reports.push(Report::Action {
        ticket,
        message: message.clone(),
    });
    poll.director
        .push(DirectorSlot::Ready(DirectorOutcome::Failed {
            tick: now,
            error: DirectorError::Instance(message),
        }));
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
            source: LoadSource::Resolve,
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

struct DirectorPlan {
    target: InstanceId,
    action: Box<str>,
    params: Params,
    kind: DirectorKind,
}

fn plan_director(
    command: DirectorCommand,
    scheduler: &Scheduler,
) -> Result<DirectorPlan, DirectorError> {
    match command {
        DirectorCommand::Switch { action, instance } => {
            let target = target_coroutine(scheduler, instance)?;
            Ok(DirectorPlan {
                target: target.id(),
                action,
                params: Params::default(),
                kind: DirectorKind::Switch,
            })
        }
        DirectorCommand::Param { params, instance } => {
            let target = target_coroutine(scheduler, instance)?;
            Ok(DirectorPlan {
                target: target.id(),
                action: target.action().into(),
                params,
                kind: DirectorKind::Param,
            })
        }
    }
}

fn target_coroutine(
    scheduler: &Scheduler,
    requested: Option<InstanceId>,
) -> Result<&Coroutine, DirectorError> {
    if let Some(id) = requested {
        return scheduler
            .coroutine(id)
            .ok_or_else(|| instance_error(scheduler, format!("unknown instance {id}")));
    }
    match scheduler.coroutines() {
        [only] => Ok(only),
        [] => Err(instance_error(scheduler, "no instance is running".into())),
        _ => Err(instance_error(
            scheduler,
            "several instances are running; give `instance` to choose one".into(),
        )),
    }
}

fn instance_error(scheduler: &Scheduler, head: String) -> DirectorError {
    let ids: Vec<String> = scheduler
        .coroutines()
        .iter()
        .map(|coroutine| coroutine.id().to_string())
        .collect();
    let listing = if ids.is_empty() {
        "no instances".to_owned()
    } else {
        format!("running instances: {}", ids.join(", "))
    };
    DirectorError::Instance(format!("{head} ({listing})").into())
}
