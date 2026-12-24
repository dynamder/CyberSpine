//! The top-level runtime: body, scheduler, arbitration and records.

use core::marker::PhantomData;
use std::collections::VecDeque;

use cyberspine_arbiter::{Arbiter, ArbiterError, Notice, NoticeSource, Sensors, TicketId};
use cyberspine_core::binfmt::ReasonView;
use cyberspine_core::binfmt::input::{InputError, ResolvedInputs};
use cyberspine_core::binfmt::load::VerifiedImage;
use cyberspine_core::exec::{Coroutine, InstanceId, SensorsView};
use cyberspine_core::rig::{BoundFingerprint, Fingerprint, MuscleType, Rig};

use crate::actions::{ActionError, ActionResolver};
pub use crate::arbitration::Fallback;
use crate::arbitration::{
    Arbitration, DirectorRecord, DirectorResolution, DirectorSlot, Effect, LoadSource, Poll,
    QueuedEffect, is_director_ticket, mark_director_effect,
};
use crate::backend::{Backend, BackendError, Shape, Snapshot};
use crate::decisions::{Log, LogError, REPLAY_FAILED};
use crate::params::{Consumed, Params};
use crate::records::{Identity, Records};
use crate::report::Report;
use crate::scheduler::{FaultRecord, Scheduler, TraceIter};
use crate::tape::{Tape, TapeError};

/// A backend and the policy its images will be admitted under.
pub struct Runtime<B: Backend, P: RigPolicy = Strict> {
    body: B,
    snapshot: SnapshotBuffers,
    scheduler: Scheduler,
    arbitration: Arbitration,
    records: Records,
    tape: Option<Tape>,
    resolver: Option<Box<dyn ActionResolver>>,
    notices: Option<Box<dyn NoticeSource>>,
    director_commands: VecDeque<DirectorCommand>,
    director_outcomes: Vec<DirectorOutcome>,
    runtime_notices: Vec<Notice>,
    params: Params,
    consumed: Consumed,
    accumulator: f64,
    max_ticks_per_frame: u32,
    overruns: u64,
    retain_sensors: bool,
    latest_sensors: Sensors,
    _policy: PhantomData<P>,
}

impl<B: Backend, P: RigPolicy> core::fmt::Debug for Runtime<B, P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Runtime")
            .field("hz", &self.scheduler.hz())
            .field("now", &self.scheduler.now())
            .field("instances", &self.scheduler.coroutines().len())
            .finish_non_exhaustive()
    }
}

/// The buffers one body sample fills.
pub(crate) struct SnapshotBuffers {
    f: Vec<f32>,
    i: Vec<i32>,
    muscles_f: Vec<f32>,
    muscles_i: Vec<i32>,
}

impl SnapshotBuffers {
    fn new(shape: Shape) -> Self {
        Self {
            f: vec![0.0; shape.sensors_f],
            i: vec![0; shape.sensors_i],
            muscles_f: vec![0.0; shape.muscles_f],
            muscles_i: vec![0; shape.muscles_i],
        }
    }

    fn snapshot(&mut self) -> Snapshot<'_> {
        Snapshot {
            f: &mut self.f,
            i: &mut self.i,
            muscles_f: &mut self.muscles_f,
            muscles_i: &mut self.muscles_i,
        }
    }

    fn view(&self) -> SensorsView<'_> {
        SensorsView::new(&self.f, &self.i, &self.muscles_f, &self.muscles_i)
    }

    /// An owned copy of the same four arrays, for an event that outlives the tick.
    fn sensors(&self) -> Sensors {
        Sensors {
            f: self.f.clone(),
            i: self.i.clone(),
            muscles_f: self.muscles_f.clone(),
            muscles_i: self.muscles_i.clone(),
        }
    }
}

/// A ruling the director asks for, applied at the next tick's arbitration point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectorCommand {
    Switch {
        action: Box<str>,
        instance: Option<InstanceId>,
    },
    Param {
        params: Params,
        instance: Option<InstanceId>,
    },
}

/// What became of one director command.
#[derive(Debug)]
pub enum DirectorOutcome {
    Applied {
        tick: u64,
        ticket: TicketId,
        action: Box<str>,
        instance: InstanceId,
    },
    Failed {
        tick: u64,
        error: DirectorError,
    },
}

/// Why a director command could not become or complete a ruling.
#[derive(Debug, thiserror::Error)]
pub enum DirectorError {
    #[error("the run ended before this command could be applied")]
    Unapplied,
    #[error(
        "no action directory was given; pass `--actions <DIR>` so the director can load actions; the load failed and instance {stopped} was stopped"
    )]
    NoActions { stopped: InstanceId },
    #[error("`{action}` cannot load: {source}; the load failed and instance {stopped} was stopped")]
    UnknownAction {
        action: Box<str>,
        #[source]
        source: ActionError,
        stopped: InstanceId,
    },
    #[error(
        "`{action}` does not fit: {source}; the load failed and instance {stopped} was stopped"
    )]
    Load {
        action: Box<str>,
        #[source]
        source: LoadError,
        stopped: InstanceId,
    },
    #[error("{0}")]
    Instance(Box<str>),
}

cyberspine_diag::codes! {
    DirectorError: Error {
        Self::Unapplied => "rt.director-unapplied",
        Self::NoActions { .. } => "rt.director-no-actions",
        Self::UnknownAction { .. } => "rt.director-unknown-action",
        Self::Load { .. } => "rt.director-load-failed",
        Self::Instance(_) => "rt.director-instance",
    }
}

/// What a fresh VM is built with.
pub struct RuntimeConfig {
    pub resolver: Option<Box<dyn ActionResolver>>,
    pub decisions: Option<Log>,
    /// The run tape, opened by the host with the image it is about to start.
    pub tape: Option<Tape>,
    pub fallback: Fallback,
    /// Host-supplied input values (`cyinevm --var`). Applied per image load.
    pub params: Params,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            resolver: None,
            decisions: None,
            tape: None,
            fallback: Fallback::Stop,
            params: Params::default(),
        }
    }
}

/// The arbiter a VM consults, plus the optional handle that reports what it
/// noticed once the run is over.
pub struct ArbiterSlot {
    pub arbiter: Box<dyn Arbiter>,
    pub notices: Option<Box<dyn NoticeSource>>,
}

impl ArbiterSlot {
    pub fn new(arbiter: impl Arbiter + 'static) -> Self {
        Self {
            arbiter: Box::new(arbiter),
            notices: None,
        }
    }
}

impl<B: Backend, P: RigPolicy> Runtime<B, P> {
    /// Build a VM around the first image and return its instance id.
    ///
    /// On failure the body comes back untouched: the image was wrong, the body
    /// was not.
    pub fn start(
        body: B,
        image: VerifiedImage,
        action: Box<str>,
        config: RuntimeConfig,
    ) -> Result<(Self, InstanceId), (B, LoadError)> {
        let shape = body.shape();
        let hz = image.header().hz;
        if let Err(error) = admit::<B, P>(&body, hz, &image) {
            return Err((body, error));
        }
        let inputs = match resolve(&image, &Params::default(), &config.params) {
            Ok(inputs) => inputs,
            Err(error) => return Err((body, error)),
        };

        let identity = Identity::of(&image);
        let layer = image.header().layer;
        // The merge vector is image-sized; the body only fills the read-backs.
        let mut scheduler = Scheduler::new(image.muscles().len(), hz);
        let mut records = Records::new(&image, config.decisions);
        let id = scheduler.insert(image, action.clone(), inputs);
        records.push_load(id, identity, action);
        debug_assert_eq!(scheduler.coroutine(id).map(Coroutine::layer), Some(layer));

        let mut consumed = Consumed::default();
        if let Some(coroutine) = scheduler.coroutine(id) {
            mark_consumed(&mut consumed, &config.params, coroutine);
        }

        Ok((
            Self {
                body,
                snapshot: SnapshotBuffers::new(shape),
                scheduler,
                arbitration: Arbitration::new(config.fallback),
                records,
                tape: config.tape,
                resolver: config.resolver,
                notices: None,
                director_commands: VecDeque::new(),
                director_outcomes: Vec::new(),
                runtime_notices: Vec::new(),
                params: config.params,
                consumed,
                accumulator: 0.0,
                max_ticks_per_frame: 8,
                overruns: 0,
                retain_sensors: false,
                latest_sensors: Sensors::default(),
                _policy: PhantomData,
            },
            id,
        ))
    }

    /// Load another action under the policy the VM was constructed with.
    ///
    /// `params` bind this instance's inputs and win over the host's values for
    /// the same name, so a ruling can pick an item slot without the host having
    /// to know it (`docs/interrupt.md` §7.2). Pass `Params::default()` to load
    /// with the host's values only.
    pub fn load(
        &mut self,
        image: VerifiedImage,
        action: Box<str>,
        params: Params,
    ) -> Result<InstanceId, LoadError> {
        admit::<B, P>(&self.body, self.scheduler.hz(), &image)?;
        let inputs = resolve(&image, &params, &self.params)?;
        let identity = Identity::of(&image);
        let id = self.scheduler.insert(image, action.clone(), inputs);
        self.records.push_load(id, identity, action);
        if let Some(coroutine) = self.scheduler.coroutine(id) {
            for name in self.params.names() {
                if coroutine.image().declares_input(name) {
                    self.consumed.record(name);
                }
            }
        }
        Ok(id)
    }

    /// Parameter names no loaded image has consumed.
    ///
    /// Not an error: a name may be meant for an action an arbiter loads later.
    /// The CLI reports the leftovers so a typo is visible.
    pub fn unused_params(&self) -> Vec<&str> {
        self.consumed.unused(&self.params).collect()
    }

    /// Remove an instance in any state, returning whether it existed.
    pub fn stop(&mut self, id: InstanceId) -> bool {
        self.scheduler.remove(id)
    }

    pub fn set_arbiter(&mut self, mut slot: ArbiterSlot) -> Vec<Notice> {
        slot.arbiter.open(self.body.rig().clone());
        let notices = self
            .notices
            .take()
            .map(|mut source| source.take_notices())
            .unwrap_or_default();
        self.notices = slot.notices;
        self.arbitration.replace(slot.arbiter);
        notices
    }

    pub fn take_notices(&mut self) -> Vec<Notice> {
        let mut notices = self
            .notices
            .as_mut()
            .map(|source| source.take_notices())
            .unwrap_or_default();
        notices.append(&mut self.runtime_notices);
        notices
    }

    pub fn take_failure(&mut self) -> Option<ArbiterError> {
        self.arbitration.take_failure()
    }

    /// Queue a director ruling; it lands at the next tick's arbitration point,
    /// before the arbiter's own batch.
    pub fn direct(&mut self, command: DirectorCommand) {
        self.director_commands.push_back(command);
    }

    /// The outcomes of the director commands applied since the last call, in
    /// command order.
    pub fn take_director_outcomes(&mut self) -> Vec<DirectorOutcome> {
        core::mem::take(&mut self.director_outcomes)
    }

    /// One tick: sample, resume, merge, commit, step, end, poll, apply, record.
    pub fn tick(&mut self) -> Result<Vec<Report>, RuntimeError> {
        self.body.sample(&mut self.snapshot.snapshot())?;

        let parked = self.scheduler.resume(&self.snapshot.view());
        let sensors = (self.tape.is_some() || !parked.is_empty() || self.retain_sensors)
            .then(|| self.snapshot.sensors());

        let dt = self.scheduler.dt();
        let commands = self.scheduler.merge();
        self.body.commit(commands, dt)?;
        self.body.step(dt)?;

        self.scheduler.end_tick();

        let now = self.scheduler.now();
        let available = self
            .resolver
            .as_ref()
            .map(|resolver| resolver.actions())
            .unwrap_or_default();
        let command = self.director_commands.pop_front();
        let poll = self.arbitration.poll(
            parked,
            &self.scheduler,
            &available,
            now,
            sensors.as_ref(),
            command,
        );

        let Poll {
            effects,
            mut reports,
            decisions,
            mut director,
            mut director_records,
            replay_failures,
            ..
        } = poll;
        for message in replay_failures {
            self.runtime_notices.push(replay_notice(&message));
        }
        self.apply(effects, &mut reports, &mut director, &mut director_records);
        for slot in director {
            self.director_outcomes.push(slot.into_outcome());
        }
        let mut written: Vec<_> = director_records
            .into_iter()
            .filter_map(DirectorRecord::into_decision)
            .collect();
        written.extend(decisions);
        if let (Some(tape), Some(sensors)) = (self.tape.as_mut(), sensors.as_ref()) {
            tape.tick(sensors);
            for record in &written {
                tape.ruling(record);
            }
        }
        self.records.write_decisions(written)?;
        if self.retain_sensors
            && let Some(sensors) = sensors
        {
            self.latest_sensors = sensors;
        }

        Ok(reports)
    }

    /// Consume wall-clock seconds and run the whole ticks they contain.
    pub fn advance(&mut self, seconds: f64) -> Result<Vec<Report>, RuntimeError> {
        self.accumulator += seconds.max(0.0);
        let dt = f64::from(self.scheduler.dt());
        let mut ticks = 0;
        let mut reports = Vec::new();

        while self.accumulator >= dt {
            if ticks >= self.max_ticks_per_frame {
                self.overruns += 1;
                self.accumulator = 0.0;
                break;
            }
            reports.extend(self.tick()?);
            self.accumulator -= dt;
            ticks += 1;
        }

        Ok(reports)
    }

    fn apply(
        &mut self,
        effects: Vec<QueuedEffect>,
        reports: &mut Vec<Report>,
        director: &mut [DirectorSlot],
        records: &mut [DirectorRecord],
    ) {
        for queued in effects {
            let step = queued.step;
            match queued.effect {
                Effect::Load {
                    ticket,
                    action,
                    params,
                    source,
                } => {
                    let loaded = match source {
                        LoadSource::Resolve | LoadSource::Switch { .. } => {
                            self.load_action(&action, params)
                        }
                        LoadSource::Param { target } => self.load_from(target, &action, params),
                    };
                    match loaded {
                        Ok(instance) => {
                            mark_director_effect(records, step);
                            if is_director_ticket(ticket) {
                                resolve_director(
                                    director,
                                    ticket,
                                    DirectorResolution::Loaded(instance),
                                );
                            }
                        }
                        Err(failure) => {
                            if is_director_ticket(ticket) {
                                if has_pending_director(director, ticket) {
                                    let error = match director_target(source) {
                                        Some(target) => failure.into_director(target),
                                        None => DirectorError::Instance(
                                            failure.to_string().into_boxed_str(),
                                        ),
                                    };
                                    resolve_director(
                                        director,
                                        ticket,
                                        DirectorResolution::Failed(error),
                                    );
                                } else {
                                    let message = failure.to_string();
                                    self.replay_failure(&message, ticket, reports);
                                }
                            } else {
                                reports.push(Report::Action {
                                    ticket,
                                    message: failure.to_string().into_boxed_str(),
                                });
                            }
                        }
                    }
                }
                Effect::Stop { ticket, instance } => {
                    if self.stop(instance) {
                        mark_director_effect(records, step);
                    } else {
                        let message = format!("instance {instance} was already gone");
                        if is_director_ticket(ticket) {
                            let error = DirectorError::Instance(message.clone().into_boxed_str());
                            if !resolve_director(
                                director,
                                ticket,
                                DirectorResolution::Failed(error),
                            ) {
                                self.replay_failure(&message, ticket, reports);
                            }
                        } else {
                            reports.push(Report::Action {
                                ticket,
                                message: message.into_boxed_str(),
                            });
                        }
                    }
                }
                Effect::Silence { ticket, instance } => {
                    if self.scheduler.silence(instance, true) {
                        mark_director_effect(records, step);
                    } else {
                        reports.push(Report::Action {
                            ticket,
                            message: format!("unknown instance {instance}").into_boxed_str(),
                        });
                    }
                }
                Effect::Restore { ticket, instance } => {
                    if self.scheduler.silence(instance, false) {
                        mark_director_effect(records, step);
                    } else {
                        reports.push(Report::Action {
                            ticket,
                            message: format!("unknown instance {instance}").into_boxed_str(),
                        });
                    }
                }
                Effect::Resume {
                    ticket,
                    instance,
                    reason,
                } => {
                    if self.scheduler.resume_parked(instance, reason).is_err() {
                        reports.push(Report::Carry {
                            ticket,
                            message: format!("instance {instance} is no longer parked")
                                .into_boxed_str(),
                        });
                    }
                }
            }
        }
    }

    fn load_action(&mut self, action: &str, params: Params) -> Result<InstanceId, LoadFailure> {
        let image = {
            let Some(resolver) = self.resolver.as_deref() else {
                return Err(LoadFailure::NoActions {
                    action: action.into(),
                });
            };
            resolver
                .resolve(action)
                .map_err(|source| LoadFailure::Resolve {
                    action: action.into(),
                    source,
                })?
        };
        self.load(image, action.into(), params)
            .map_err(|source| LoadFailure::Load {
                action: action.into(),
                source,
            })
    }

    fn load_from(
        &mut self,
        target: InstanceId,
        action: &str,
        params: Params,
    ) -> Result<InstanceId, LoadFailure> {
        let image = self
            .scheduler
            .coroutine(target)
            .map(|coroutine| coroutine.image().clone())
            .ok_or(LoadFailure::TargetGone { instance: target })?;
        self.load(image, action.into(), params)
            .map_err(|source| LoadFailure::Load {
                action: action.into(),
                source,
            })
    }

    fn replay_failure(&mut self, message: &str, ticket: TicketId, reports: &mut Vec<Report>) {
        reports.push(Report::Action {
            ticket,
            message: message.into(),
        });
        self.runtime_notices.push(replay_notice(message));
    }

    pub fn now(&self) -> u64 {
        self.scheduler.now()
    }

    pub fn dt(&self) -> f32 {
        self.scheduler.dt()
    }

    pub fn hz(&self) -> cyberspine_core::isa::clock::Hz {
        self.scheduler.hz()
    }

    pub fn shape(&self) -> Shape {
        self.body.shape()
    }

    /// The body's declaration: what its slots are called. One per session —
    /// every image is bound to the same rig, so it never changes.
    pub fn rig(&self) -> &Rig {
        self.body.rig()
    }

    pub fn overruns(&self) -> u64 {
        self.overruns
    }

    /// Keep the body's latest sample for [`Runtime::latest_sensors`].
    ///
    /// Off by default so a run that never asks for it clones no sample.
    pub fn set_sensor_retention(&mut self, retain: bool) {
        if retain && !self.retain_sensors {
            self.retain_sensors = true;
            self.latest_sensors = self.snapshot.sensors();
        } else if !retain {
            self.retain_sensors = false;
        }
    }

    /// The last sample the body reported; zeros once retention is enabled
    /// before the first tick.
    pub fn latest_sensors(&self) -> &Sensors {
        &self.latest_sensors
    }

    /// The string variables of one loaded instance, in its `vars_s` order.
    pub fn string_vars(&self, id: InstanceId) -> Option<Vec<&str>> {
        let coroutine = self.scheduler.coroutine(id)?;
        let count = coroutine.image().vars_s().len();
        Some(
            (0..count)
                .filter_map(|index| coroutine.vs(index as u32))
                .collect(),
        )
    }

    pub fn instances(&self) -> usize {
        self.scheduler.coroutines().len()
    }

    pub fn is_idle(&self) -> bool {
        self.scheduler.is_idle()
    }

    pub fn instance(&self, id: InstanceId) -> Option<&Coroutine> {
        self.scheduler.coroutine(id)
    }

    pub fn body(&self) -> &B {
        &self.body
    }

    pub fn body_mut(&mut self) -> &mut B {
        &mut self.body
    }

    pub fn scheduler(&self) -> &Scheduler {
        &self.scheduler
    }

    pub fn records(&self) -> &Records {
        &self.records
    }

    pub fn loaded(&self) -> &[crate::records::Loaded] {
        self.records.loads().loaded()
    }

    pub fn faults(&self) -> &[FaultRecord] {
        self.scheduler.faults()
    }

    pub fn take_faults(&mut self) -> Vec<FaultRecord> {
        self.scheduler.take_faults()
    }

    pub fn set_tracing(&mut self, tracing: bool) {
        self.scheduler.set_tracing(tracing);
    }

    pub fn tracing(&self) -> bool {
        self.scheduler.tracing()
    }

    pub fn set_trace_capacity(&mut self, ticks: usize) {
        self.scheduler.set_trace_capacity(ticks);
    }

    pub fn trace(&self) -> TraceIter<'_> {
        self.scheduler.trace()
    }

    pub fn trace_dropped(&self) -> u64 {
        self.scheduler.trace_dropped()
    }

    pub fn set_max_ticks_per_frame(&mut self, ticks: u32) {
        self.max_ticks_per_frame = ticks.max(1);
    }

    /// Close the tape and flush the decision log, when this run keeps either.
    pub fn finish(self) -> Result<(), RuntimeError> {
        if let Some(tape) = self.tape {
            tape.finish()?;
        }
        self.records.finish()?;
        Ok(())
    }
}

fn replay_notice(message: &str) -> Notice {
    Notice::new(
        REPLAY_FAILED,
        format!("a recorded director ruling could not be applied: {message}"),
    )
    .with_help(
        "the replay diverged from the recording: the same action against the same body should reproduce it",
    )
}

fn has_pending_director(slots: &[DirectorSlot], ticket: TicketId) -> bool {
    slots
        .iter()
        .any(|slot| matches!(slot, DirectorSlot::Pending { ticket: t, .. } if *t == ticket))
}

fn resolve_director(
    slots: &mut [DirectorSlot],
    ticket: TicketId,
    resolution: DirectorResolution,
) -> bool {
    match slots
        .iter_mut()
        .find(|slot| matches!(slot, DirectorSlot::Pending { ticket: t, .. } if *t == ticket))
    {
        Some(slot) => {
            slot.resolve(ticket, resolution);
            true
        }
        None => false,
    }
}

fn director_target(source: LoadSource) -> Option<InstanceId> {
    match source {
        LoadSource::Resolve => None,
        LoadSource::Switch { target } | LoadSource::Param { target } => Some(target),
    }
}

#[derive(Debug, thiserror::Error)]
enum LoadFailure {
    #[error("cannot load `{action}` because no action directory was given")]
    NoActions { action: Box<str> },
    #[error("`{action}` cannot load: {source}")]
    Resolve {
        action: Box<str>,
        #[source]
        source: ActionError,
    },
    #[error("`{action}` does not fit: {source}")]
    Load {
        action: Box<str>,
        #[source]
        source: LoadError,
    },
    #[error("instance {instance} is no longer running")]
    TargetGone { instance: InstanceId },
}

impl LoadFailure {
    fn into_director(self, stopped: InstanceId) -> DirectorError {
        match self {
            Self::NoActions { .. } => DirectorError::NoActions { stopped },
            Self::Resolve { action, source } => DirectorError::UnknownAction {
                action,
                source,
                stopped,
            },
            Self::Load { action, source } => DirectorError::Load {
                action,
                source,
                stopped,
            },
            Self::TargetGone { instance } => {
                DirectorError::Instance(format!("instance {instance} is no longer running").into())
            }
        }
    }
}

/// Why a tick could not complete.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Backend(#[from] BackendError),
    #[error(transparent)]
    Decisions(#[from] LogError),
    #[error(transparent)]
    Tape(#[from] TapeError),
}

/// What a VM demands of an image's identity.
pub trait RigPolicy {
    fn check(declared: Fingerprint, backend: BoundFingerprint) -> Result<(), LoadError>;
}

/// The default: the image must name this body, and a body-less image is refused.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Strict;

/// Accepts an image that names no body; an image that names one is still
/// checked, so this is not "run anything".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Permissive;

/// Binds an image by shape only, because the body has no identity to offer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShapeOnly;

impl RigPolicy for Strict {
    fn check(declared: Fingerprint, backend: BoundFingerprint) -> Result<(), LoadError> {
        if declared == backend.fingerprint() {
            return Ok(());
        }
        if declared.is_unbound() {
            return Err(LoadError::Unbound);
        }
        Err(LoadError::RigMismatch { declared, backend })
    }
}

impl RigPolicy for Permissive {
    fn check(declared: Fingerprint, backend: BoundFingerprint) -> Result<(), LoadError> {
        if declared.is_unbound() {
            return Ok(());
        }
        Strict::check(declared, backend)
    }
}

impl RigPolicy for ShapeOnly {
    fn check(_declared: Fingerprint, _backend: BoundFingerprint) -> Result<(), LoadError> {
        Ok(())
    }
}

/// The VM's own refusals, all of them about compatibility rather than validity.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("the image was assembled for rig {declared}, this backend implements {backend}")]
    RigMismatch {
        declared: Fingerprint,
        backend: BoundFingerprint,
    },
    #[error(
        "the image carries no rig fingerprint; load it with a permissive VM (`Runtime<_, Permissive>`) to run it anyway"
    )]
    Unbound,
    #[error("the image's {table} table has {declared} entries, the backend reports {host}")]
    ShapeMismatch {
        table: &'static str,
        declared: usize,
        host: usize,
    },
    #[error("image declares {declared} Hz, the VM is already ticking at {host} Hz")]
    Hz { declared: u32, host: u32 },
    #[error(transparent)]
    Input(#[from] InputError),
}

cyberspine_diag::codes! {
    LoadError: Error {
        Self::RigMismatch { .. } => "rt.rig-mismatch",
        Self::Unbound => "rt.rig-unbound",
        Self::ShapeMismatch { .. } => "rt.shape-mismatch",
        Self::Hz { .. } => "rt.hz-mismatch",
        Self::Input(_) => "rt.input",
    }
}

/// Resolve one image's inputs: the load's bindings win over the host's.
fn resolve(
    image: &VerifiedImage,
    load: &Params,
    host: &Params,
) -> Result<ResolvedInputs, LoadError> {
    image
        .image()
        .resolve_inputs(|name| load.get(name).or_else(|| host.get(name)))
        .map_err(LoadError::Input)
}

/// Record every parameter name this coroutine's image declares.
fn mark_consumed(consumed: &mut Consumed, params: &Params, coroutine: &Coroutine) {
    for name in params.names() {
        if coroutine.image().declares_input(name) {
            consumed.record(name);
        }
    }
}

fn admit<B: Backend, P: RigPolicy>(
    backend: &B,
    hz: cyberspine_core::isa::clock::Hz,
    image: &VerifiedImage,
) -> Result<(), LoadError> {
    P::check(image.header().rig, backend.fingerprint())?;
    let (sensors_f, sensors_i) = image.plan().backend_counts();
    let declared = Shape {
        muscles_f: image
            .muscles()
            .iter()
            .filter(|muscle| muscle.ty == MuscleType::F32)
            .count(),
        muscles_i: image
            .muscles()
            .iter()
            .filter(|muscle| muscle.ty == MuscleType::I32)
            .count(),
        sensors_f,
        sensors_i,
    };
    check_shape(backend.shape(), declared)?;
    if image.header().hz != hz {
        return Err(LoadError::Hz {
            declared: image.header().hz.get(),
            host: hz.get(),
        });
    }
    Ok(())
}

fn check_shape(host: Shape, image: Shape) -> Result<(), LoadError> {
    for (table, declared, host) in [
        ("muscles_f", image.muscles_f, host.muscles_f),
        ("muscles_i", image.muscles_i, host.muscles_i),
        ("sensors_f", image.sensors_f, host.sensors_f),
        ("sensors_i", image.sensors_i, host.sensors_i),
    ] {
        if declared != host {
            return Err(LoadError::ShapeMismatch {
                table,
                declared,
                host,
            });
        }
    }
    Ok(())
}
