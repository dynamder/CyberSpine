//! The top-level runtime: body, scheduler, arbitration and records.

use core::marker::PhantomData;

use cyberspine_arbiter::{
    Arbiter, ArbiterError, Notice, NoticeSource, Sensors, TicketId, Vocabulary,
};
use cyberspine_core::binfmt::input::{InputError, ResolvedInputs};
use cyberspine_core::binfmt::load::VerifiedImage;
use cyberspine_core::binfmt::plan::{SensorFSource, SensorISource};
use cyberspine_core::exec::{Coroutine, InstanceId, SensorsView};
use cyberspine_core::rig::{BoundFingerprint, Fingerprint, MuscleType};

use crate::actions::ActionResolver;
pub use crate::arbitration::Fallback;
use crate::arbitration::{Arbitration, Effect};
use crate::backend::{Backend, BackendError, Shape, Snapshot};
use crate::decisions::{Log, LogError};
use crate::params::{Consumed, Params};
use crate::record::{Tape, TapeError};
use crate::records::{Identity, Records};
use crate::report::Report;
use crate::scheduler::{FaultRecord, Scheduler, TraceIter};

/// A backend and the policy its images will be admitted under.
pub struct Runtime<B: Backend, P: RigPolicy = Strict> {
    body: B,
    snapshot: SnapshotBuffers,
    scheduler: Scheduler,
    arbitration: Arbitration,
    records: Records,
    record: Option<Tape>,
    vocabulary: Vocabulary,
    resolver: Option<Box<dyn ActionResolver>>,
    notices: Option<Box<dyn NoticeSource>>,
    params: Params,
    consumed: Consumed,
    accumulator: f64,
    max_ticks_per_frame: u32,
    overruns: u64,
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

/// What a fresh VM is built with.
pub struct RuntimeConfig {
    pub resolver: Option<Box<dyn ActionResolver>>,
    pub decisions: Option<Log>,
    /// The run tape, opened by the host with the image it is about to start.
    pub record: Option<Tape>,
    pub fallback: Fallback,
    /// Host-supplied input values (`cyinevm --var`). Applied per image load.
    pub params: Params,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            resolver: None,
            decisions: None,
            record: None,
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
        let vocabulary = vocabulary(&image);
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
                record: config.record,
                vocabulary,
                resolver: config.resolver,
                notices: None,
                params: config.params,
                consumed,
                accumulator: 0.0,
                max_ticks_per_frame: 8,
                overruns: 0,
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
        slot.arbiter.open(self.vocabulary.clone());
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
        self.notices
            .as_mut()
            .map(|source| source.take_notices())
            .unwrap_or_default()
    }

    pub fn take_failure(&mut self) -> Option<ArbiterError> {
        self.arbitration.take_failure()
    }

    /// One tick: sample, resume, merge, commit, step, end, poll, apply, record.
    pub fn tick(&mut self) -> Result<Vec<Report>, RuntimeError> {
        self.body.sample(&mut self.snapshot.snapshot())?;

        let parked = self.scheduler.resume(&self.snapshot.view());
        let tick = self.scheduler.now();
        let sensors =
            (self.record.is_some() || !parked.is_empty()).then(|| self.snapshot.sensors());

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
        let poll =
            self.arbitration
                .poll(parked, &self.scheduler, &available, now, sensors.as_ref());

        let mut reports = poll.reports;
        self.apply(poll.effects, &mut reports);

        if let Some(tape) = self.record.as_mut() {
            let sensors = sensors
                .as_ref()
                .expect("recording a tick implies a snapshot");
            tape.tick(tick, sensors)?;
            for record in &poll.decisions {
                tape.ruling(record)?;
            }
        }
        self.records.write_decisions(poll.decisions)?;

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

    fn apply(&mut self, effects: Vec<Effect>, reports: &mut Vec<Report>) {
        for effect in effects {
            match effect {
                Effect::Load {
                    ticket,
                    action,
                    params,
                } => self.load_action(ticket, &action, params, reports),
                Effect::Stop { ticket, instance } => {
                    if !self.stop(instance) {
                        reports.push(Report::Action {
                            ticket,
                            message: format!("instance {instance} was already gone")
                                .into_boxed_str(),
                        });
                    }
                }
                Effect::Silence { ticket, instance } => {
                    if !self.scheduler.silence(instance, true) {
                        reports.push(Report::Action {
                            ticket,
                            message: format!("unknown instance {instance}").into_boxed_str(),
                        });
                    }
                }
                Effect::Restore { ticket, instance } => {
                    if !self.scheduler.silence(instance, false) {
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

    fn load_action(
        &mut self,
        ticket: TicketId,
        action: &str,
        params: Params,
        reports: &mut Vec<Report>,
    ) {
        let resolved = match self.resolver.as_deref() {
            Some(resolver) => resolver.resolve(action),
            None => {
                reports.push(Report::Action {
                    ticket,
                    message: format!(
                        "cannot load `{action}` because no action directory was given"
                    )
                    .into_boxed_str(),
                });
                return;
            }
        };
        let image = match resolved {
            Ok(image) => image,
            Err(error) => {
                reports.push(Report::Action {
                    ticket,
                    message: format!("`{action}` cannot load: {error}").into_boxed_str(),
                });
                return;
            }
        };
        if let Err(error) = self.load(image, action.into(), params) {
            reports.push(Report::Action {
                ticket,
                message: format!("`{action}` does not fit: {error}").into_boxed_str(),
            });
        }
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

    /// What the body's slots are called. One per session: every image is bound to
    /// the same rig, so the vocabulary never changes after the first load.
    pub fn vocabulary(&self) -> &Vocabulary {
        &self.vocabulary
    }

    pub fn overruns(&self) -> u64 {
        self.overruns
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
        if let Some(tape) = self.record {
            tape.finish()?;
        }
        self.records.finish()?;
        Ok(())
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
    Record(#[from] TapeError),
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

/// The image's names, in the order a snapshot reports their values.
///
/// The muscle table is already in read-back order; the sensor tables are not, so
/// their `Backend` slots are resolved through the plan instead of by iteration.
pub fn vocabulary(image: &VerifiedImage) -> Vocabulary {
    let mut muscles_f = Vec::new();
    let mut muscles_i = Vec::new();
    for muscle in image.muscles() {
        let name: Box<str> = image.name(muscle.name).into();
        match muscle.ty {
            MuscleType::F32 => muscles_f.push(name),
            MuscleType::I32 => muscles_i.push(name),
            MuscleType::String => {}
        }
    }

    Vocabulary {
        muscles_f,
        muscles_i,
        sensors_f: observables_f(image),
        sensors_i: observables_i(image),
    }
}

fn observables_f(image: &VerifiedImage) -> Vec<Box<str>> {
    let (count, _) = image.plan().backend_counts();
    let mut names = vec![Box::<str>::default(); count];
    for (sensor, source) in image.sensors_f().iter().zip(&image.plan().f) {
        if let SensorFSource::Backend(slot) = source {
            names[*slot] = image.name(sensor.name).into();
        }
    }
    names
}

fn observables_i(image: &VerifiedImage) -> Vec<Box<str>> {
    let (_, count) = image.plan().backend_counts();
    let mut names = vec![Box::<str>::default(); count];
    for (sensor, source) in image.sensors_i().iter().zip(&image.plan().i) {
        if let SensorISource::Backend(slot) = source {
            names[*slot] = image.name(sensor.name).into();
        }
    }
    names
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
