//! The tick loop (`docs/isa.md` §8.4): sample, resume, merge, commit, step.
//!
//! This is the only place that owns `now`, load order and the command merge.
//! The VM executes one instance at a time and never sees any of it.
//!
//! Before any of that, loading is where an image meets the body it was assembled
//! for: the fingerprints are compared, and a mismatch is refused
//! (`docs/isa.md` §13.3). Nothing here compares names — they became indices at
//! assembly time.
//!
//! # Two types, because a clock needs an image
//!
//! A [`Host`] holds a backend and nothing else: it has no clock, so it cannot
//! tick, and the "tick before any image" state is not representable. [`Host::load`]
//! consumes it and yields a [`Session`], which is the ticking type. A session never
//! has zero images, and its `hz`/`dt`/`shape` are plain values rather than options.
//!
//! # The tick loop is the body's lifeline
//!
//! Ticking is what drives the body. An action that has halted stops *publishing*,
//! but its effect on the body does not vanish: the merged vector becomes all
//! `None`, and `None` means "no instance published this muscle" — the backend
//! keeps the last commanded value (`docs/isa.md` §9.2). That is what makes "raise
//! a hand and hold it" a real state rather than a program that has to keep running.
//! So `tick` never short-circuits: a host with no instances still samples, commits
//! and steps, and only the per-instance work disappears.

use core::marker::PhantomData;

use std::collections::HashMap;

use cyberspine_core::binfmt::load::VerifiedImage;
use cyberspine_core::exec::{Coroutine, InstanceId, InterruptError, SensorsView, Status};
use cyberspine_core::isa::clock::Hz;
use cyberspine_core::rig::{BoundFingerprint, Fingerprint};

use crate::backend::{Backend, BackendError, Shape, Snapshot};
use crate::scheduler::{FaultRecord, Scheduler, TraceIter};

/// One interrupt a guest raised, ready for the host to answer.
///
/// The reason is already rendered: the template names registers and variables,
/// and by the time the host sees this the instance is frozen, so the text is
/// exactly what the guest meant at the `INTR` (`docs/isa.md` §4.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interrupt {
    pub instance: InstanceId,
    /// The `INTR` instruction; the resume point is `pc + 1`.
    pub pc: usize,
    pub tick: u64,
    /// The stored template — a stable key for a programmatic arbiter.
    pub format: Box<str>,
    /// The interpolated text — what a human or an LLM reads.
    pub reason: Box<str>,
    reason_id: u32,
    seq: u64,
}

impl Interrupt {
    /// The image-local reason index, for a handler that switches on the kind
    /// rather than parsing the text.
    pub fn reason_id(&self) -> u32 {
        self.reason_id
    }

    /// The session-wide sequence number. Together with the instance it makes a
    /// ticket single-use: a stale one cannot release a later interrupt.
    pub fn seq(&self) -> u64 {
        self.seq
    }
}

/// What the host does with an interrupt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Release the instance; it resumes at the instruction after the `INTR`.
    Continue,
    /// Drop the instance and its state. The body keeps the last published
    /// command, which is what "stop" means physically.
    Stop,
}

/// One verdict, and whether it is the last one.
///
/// The marker sits outside [`Verdict`] on purpose: `Continue` / `Stop` stay
/// atomic, and "this round did not decide" is not a third verdict. An interrupt
/// may be ruled on several times — a fallback rule first, an LLM later — and only
/// a `Finished` ruling consumes the ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ruling {
    /// This round did not decide. The instance stays parked and the ticket stays
    /// live for the next adjudicator.
    Unfinished,
    /// The verdict is final; the ticket is consumed.
    Finished(Verdict),
}

/// What [`Session::resolve`] did with the ticket.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// The ticket was not consumed. It comes back still valid, so a multi-round
    /// caller cannot lose it.
    Parked(Interrupt),
    /// The ticket is consumed: the instance was released or removed.
    Settled,
}

/// Why a verdict could not be applied.
#[derive(Debug, thiserror::Error)]
pub enum DecideError {
    #[error("instance {0} is not in this session")]
    UnknownInstance(InstanceId),
    #[error("the interrupt ticket is stale")]
    Stale,
    #[error(transparent)]
    Interrupt(#[from] InterruptError),
}

/// The host's own refusals, all of them about compatibility rather than validity:
/// a `VerifiedImage` is a legal action, but it may still be an action for another
/// body, another clock, or another shape.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("the image was assembled for rig {declared}, this backend implements {backend}")]
    RigMismatch {
        declared: Fingerprint,
        backend: BoundFingerprint,
    },
    #[error(
        "the image carries no rig fingerprint; load it with a permissive host (`Host::permissive`) to run it anyway"
    )]
    Unbound,
    #[error("the image's {table} table has {declared} entries, the backend reports {host}")]
    ShapeMismatch {
        table: &'static str,
        declared: usize,
        host: usize,
    },
    #[error("image declares {declared} Hz, the session is already ticking at {host} Hz")]
    Hz { declared: u32, host: u32 },
}

cyberspine_diag::codes! {
    LoadError: Error {
        Self::RigMismatch { .. } => "rt.rig-mismatch",
        Self::Unbound => "rt.rig-unbound",
        Self::ShapeMismatch { .. } => "rt.shape-mismatch",
        Self::Hz { .. } => "rt.hz-mismatch",
    }
}

/// What a host demands of an image's identity.
///
/// The fingerprint proves the image was assembled for *this* body; it does not
/// and cannot prove anything about the body's honesty (`docs/isa.md` §13.3). The
/// policy decides what to do when the only thing on offer is "no identity at all".
pub trait RigPolicy {
    fn check(declared: Fingerprint, backend: BoundFingerprint) -> Result<(), LoadError>;
}

/// The default: the image must name this body, and a body-less image is refused.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Strict;

/// Accepts an image that names no body; an image that names one is still
/// checked, so this is not "run anything".
///
/// For paths that legitimately have no rig: tests, and firmware that runs
/// hand-built images. A real host must not use this — under [`Strict`] the
/// question "was this action built for this body" is a machine check.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Permissive;

/// Binds an image by shape only, because the body has no identity to offer.
///
/// The built-in dummy is the only body like this: it rebuilds its rig from the
/// image's own name table, so its fingerprint says nothing about the device.
/// That is a different statement from [`Permissive`] — "this body cannot prove
/// who it is", not "this image need not say who it is for" — and a real body
/// must never be driven under it.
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

/// A backend and the policy it will load images under: no images, no clock, no
/// `tick`. The only thing it can do is [`Host::load`].
pub struct Host<B: Backend, P: RigPolicy = Strict> {
    backend: B,
    _policy: PhantomData<P>,
}

/// Hand-written so a caller can `expect` on a load result without the backend
/// having to be printable: a host is nothing but a backend and a policy.
impl<B: Backend, P: RigPolicy> core::fmt::Debug for Host<B, P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Host").finish_non_exhaustive()
    }
}

impl<B: Backend> Host<B, Strict> {
    pub fn new(backend: B) -> Self {
        Self::with_policy(backend)
    }

    /// Accept images assembled without a rig, and keep everything else strict.
    ///
    /// One-way on purpose: once a host has loaded a body-less image, "the host
    /// only ever ran images for this body" is no longer a fact, and un-saying it
    /// would not make it true.
    pub fn permissive(self) -> Host<B, Permissive> {
        Host::with_policy(self.backend)
    }
}

impl<B: Backend, P: RigPolicy> Host<B, P> {
    /// A host whose identity policy is the type `P`; `new` and `permissive` are
    /// the two common cases.
    pub fn with_policy(backend: B) -> Self {
        Self {
            backend,
            _policy: PhantomData,
        }
    }

    /// Load the first action, turning the host into a ticking [`Session`].
    ///
    /// The instance id comes back alongside the session — it is the handle the
    /// caller has on the action it just started, and there is no other way to
    /// name it.
    ///
    /// On failure the host comes back untouched: the image was wrong, the host
    /// was not, and a caller that wants to try another image should not have to
    /// rebuild the backend to do it.
    pub fn load(
        self,
        image: VerifiedImage,
    ) -> Result<(Session<B, P>, InstanceId), (Self, LoadError)> {
        self.load_named(image, Box::default())
    }

    /// [`Host::load`] with the action name the interrupt should report.
    pub fn load_named(
        self,
        image: VerifiedImage,
        action: Box<str>,
    ) -> Result<(Session<B, P>, InstanceId), (Self, LoadError)> {
        let shape = self.backend.shape();
        if let Err(error) = admit::<B, P>(&self.backend, shape, &image) {
            return Err((self, error));
        }

        let hz = image.header().hz;
        let mut session = Session {
            backend: self.backend,
            shape,
            scheduler: Scheduler::new(shape.muscles, hz),
            pending: HashMap::new(),
            interrupts: Vec::new(),
            next_seq: 0,
            rig_f: vec![0.0; shape.sensors_f],
            rig_i: vec![0; shape.sensors_i],
            rig_muscles: vec![0.0; shape.muscles],
            accumulator: 0.0,
            max_ticks_per_frame: 8,
            overruns: 0,
            _policy: PhantomData,
        };
        // `admit` already passed for this exact image, so the insert cannot
        // fail; it goes through the same private path a later `load` uses.
        let id = session.scheduler.insert(image, action);
        Ok((session, id))
    }
}

/// The identity and shape checks, in one place so a first load and a later load
/// cannot disagree about what "fits" means.
fn admit<B: Backend, P: RigPolicy>(
    backend: &B,
    host: Shape,
    image: &VerifiedImage,
) -> Result<(), LoadError> {
    P::check(image.header().rig, backend.fingerprint())?;
    let (sensors_f, sensors_i) = image.plan().backend_counts();
    let image = Shape {
        muscles: image.muscles().len(),
        sensors_f,
        sensors_i,
    };
    check_shape(host, image)
}

fn check_shape(host: Shape, image: Shape) -> Result<(), LoadError> {
    for (table, declared, host) in [
        ("muscles", image.muscles, host.muscles),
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

/// A backend, its frozen shape, and the scheduler that drives the coroutines.
pub struct Session<B: Backend, P: RigPolicy = Strict> {
    backend: B,
    shape: Shape,
    scheduler: Scheduler,
    /// The ticket sequence each parked instance is waiting on. Ticket identity
    /// belongs to the layer above; a session only remembers which one is live.
    pending: HashMap<InstanceId, u64>,
    interrupts: Vec<Interrupt>,
    next_seq: u64,
    rig_f: Vec<f32>,
    rig_i: Vec<i32>,
    rig_muscles: Vec<f32>,
    accumulator: f64,
    max_ticks_per_frame: u32,
    overruns: u64,
    _policy: PhantomData<P>,
}

impl<B: Backend, P: RigPolicy> core::fmt::Debug for Session<B, P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Session")
            .field("hz", &self.scheduler.hz())
            .field("shape", &self.shape)
            .field("now", &self.scheduler.now())
            .field("instances", &self.scheduler.coroutines().len())
            .finish_non_exhaustive()
    }
}

impl<B: Backend, P: RigPolicy> Session<B, P> {
    /// Load another action into this session.
    ///
    /// The first image fixed the clock; every later image has to agree with it,
    /// with the backend's shape and with the identity policy. Names became
    /// indices at assembly time, so nothing here compares strings.
    pub fn load(&mut self, image: VerifiedImage) -> Result<InstanceId, LoadError> {
        self.load_named(image, Box::default())
    }

    /// Load another action and remember the name it was loaded under.
    pub fn load_named(
        &mut self,
        image: VerifiedImage,
        action: Box<str>,
    ) -> Result<InstanceId, LoadError> {
        admit::<B, P>(&self.backend, self.shape, &image)?;
        let hz = image.header().hz;
        if hz != self.scheduler.hz() {
            return Err(LoadError::Hz {
                declared: hz.get(),
                host: self.scheduler.hz().get(),
            });
        }
        Ok(self.scheduler.insert(image, action))
    }

    /// One tick: sample, resume everything due, merge, hand over, step.
    ///
    /// Never short-circuits, not even with no instances: the last three calls are
    /// how the body keeps holding what it was last told.
    ///
    /// The body is the only fallible part. An `Err` ends the tick on the spot:
    /// instances already resumed keep their state, but nothing is merged, nothing
    /// reaches the body and the clock does not advance. The body is gone at that
    /// point, so a caller must stop ticking this session.
    pub fn tick(&mut self) -> Result<(), BackendError> {
        self.sample()?;

        let parked = {
            let sensors = SensorsView::new(&self.rig_f, &self.rig_i, &self.rig_muscles);
            self.scheduler.resume(&sensors)
        };

        let mut interrupts = Vec::new();
        for parked in parked {
            // The coroutine is frozen from here until it is answered, so this is
            // the one moment the template and the values agree.
            let coroutine = self
                .scheduler
                .coroutine(parked.instance)
                .expect("a parked coroutine is still in the scheduler");
            let format: Box<str> = coroutine.image().reason(parked.reason as usize).into();
            let reason = coroutine.render_reason(parked.reason);
            let seq = self.next_seq;
            self.next_seq += 1;
            self.pending.insert(parked.instance, seq);
            interrupts.push(Interrupt {
                instance: parked.instance,
                pc: parked.pc,
                tick: parked.tick,
                format,
                reason,
                reason_id: parked.reason,
                seq,
            });
        }

        let dt = self.scheduler.dt();
        let commands = self.scheduler.merge();
        self.backend.commit(commands, dt)?;
        self.backend.step(self.scheduler.dt())?;
        self.scheduler.end_tick();
        self.interrupts.extend(interrupts);
        Ok(())
    }

    /// Consume wall-clock seconds and run the whole ticks they contain.
    ///
    /// The remainder stays here: it is host timing, and it never enters a tick.
    /// A frame that asks for more than [`Session::set_max_ticks_per_frame`] ticks
    /// drops its remainder and counts one overrun, so a slow frame can never
    /// spiral. A failed tick ends the frame immediately, so the caller learns
    /// about the body instead of losing it behind a loop.
    pub fn advance(&mut self, seconds: f64) -> Result<(), BackendError> {
        self.accumulator += seconds.max(0.0);
        let dt = f64::from(self.scheduler.dt());
        let mut ticks = 0;
        while self.accumulator >= dt {
            if ticks >= self.max_ticks_per_frame {
                self.overruns += 1;
                self.accumulator = 0.0;
                break;
            }
            self.tick()?;
            self.accumulator -= dt;
            ticks += 1;
        }
        Ok(())
    }

    pub fn now(&self) -> u64 {
        self.scheduler.now()
    }

    pub fn dt(&self) -> f32 {
        self.scheduler.dt()
    }

    pub fn hz(&self) -> Hz {
        self.scheduler.hz()
    }

    /// The shape every image in this session had to agree with.
    pub fn shape(&self) -> Shape {
        self.shape
    }

    pub fn overruns(&self) -> u64 {
        self.overruns
    }

    pub fn instances(&self) -> usize {
        self.scheduler.coroutines().len()
    }

    /// No instances at all — everything halted or faulted.
    ///
    /// Observation only: an idle session still ticks, because the body still
    /// needs driving. A caller uses this to decide whether to keep a frame loop
    /// running, not to skip [`Session::tick`].
    pub fn is_idle(&self) -> bool {
        self.scheduler.is_idle()
    }

    pub fn instance(&self, id: InstanceId) -> Option<&Coroutine> {
        self.scheduler.coroutine(id)
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Start or stop recording the per-tick command vector.
    ///
    /// Turning tracing on allocates the ring ([`crate::scheduler::DEFAULT_TRACE_CAPACITY`] ticks,
    /// or whatever [`Session::set_trace_capacity`] last asked for); turning it off
    /// clears it and keeps the allocation.
    pub fn set_tracing(&mut self, tracing: bool) {
        self.scheduler.set_tracing(tracing);
    }

    pub fn tracing(&self) -> bool {
        self.scheduler.tracing()
    }

    /// Resize the ring. Zero turns recording into a no-op that still counts
    /// [`Session::trace_dropped`].
    pub fn set_trace_capacity(&mut self, ticks: usize) {
        self.scheduler.set_trace_capacity(ticks);
    }

    /// The recorded ticks, oldest first.
    pub fn trace(&self) -> TraceIter<'_> {
        self.scheduler.trace()
    }

    /// How many tick records were overwritten by later ones.
    ///
    /// The ring is a sample, not a log: a consumer that does not drain it will
    /// see this number grow, and that is the honest signal that its window is
    /// shorter than the run.
    pub fn trace_dropped(&self) -> u64 {
        self.scheduler.trace_dropped()
    }

    /// Every fault since the last [`Session::take_faults`], oldest first.
    pub fn faults(&self) -> &[FaultRecord] {
        self.scheduler.faults()
    }

    /// Drain the fault log: the records the caller has not been told about yet.
    ///
    /// Drained rather than capped — a fault is rare, and dropping the oldest
    /// record would be exactly the silence this log exists to rule out. A caller
    /// that never drains it therefore grows without bound.
    pub fn take_faults(&mut self) -> Vec<FaultRecord> {
        self.scheduler.take_faults()
    }

    /// Every interrupt the caller has not drained yet, oldest first.
    pub fn interrupts(&self) -> &[Interrupt] {
        &self.interrupts
    }

    /// Drain the interrupt queue.
    ///
    /// Draining does not decide anything: a parked instance stays parked until
    /// [`Session::resolve`] or [`Session::unload`], which is the fail-safe the
    /// design relies on — a host that forgets to answer cannot accidentally run
    /// the guest again.
    pub fn take_interrupts(&mut self) -> Vec<Interrupt> {
        core::mem::take(&mut self.interrupts)
    }

    /// Instances parked on an interrupt, in load order.
    pub fn parked(&self) -> Vec<InstanceId> {
        self.scheduler
            .coroutines()
            .iter()
            .filter(|coroutine| coroutine.status() == Status::Interrupted)
            .map(|coroutine| coroutine.id())
            .collect()
    }

    /// Answer one interrupt, for this round or for good.
    ///
    /// [`Ruling::Unfinished`] validates the ticket without touching the instance
    /// and hands it back as [`Resolution::Parked`]. The check is what lets a
    /// multi-round caller notice that someone else unloaded the instance during
    /// an earlier round, instead of learning it at the end.
    ///
    /// [`Ruling::Finished`] is the S1 contract: `Continue` releases the instance,
    /// `Stop` removes it and its state, and the ticket is consumed either way.
    /// A stale ticket stays harmless because `seq` is checked against the parked
    /// instance.
    pub fn resolve(
        &mut self,
        interrupt: Interrupt,
        ruling: Ruling,
    ) -> Result<Resolution, DecideError> {
        if self.scheduler.coroutine(interrupt.instance).is_none() {
            return Err(DecideError::UnknownInstance(interrupt.instance));
        }
        if self.pending.get(&interrupt.instance).copied() != Some(interrupt.seq) {
            return Err(DecideError::Stale);
        }

        match ruling {
            Ruling::Unfinished => {
                // `pending` is set when the coroutine turns `Interrupted` and
                // cleared when it leaves, so the check above already proves it.
                debug_assert!(
                    self.scheduler
                        .is_parked(interrupt.instance, interrupt.reason_id())
                );
                Ok(Resolution::Parked(interrupt))
            }
            Ruling::Finished(Verdict::Continue) => {
                self.scheduler
                    .resume_parked(interrupt.instance, interrupt.reason_id)?;
                self.pending.remove(&interrupt.instance);
                Ok(Resolution::Settled)
            }
            Ruling::Finished(Verdict::Stop) => {
                self.scheduler.remove(interrupt.instance);
                self.pending.remove(&interrupt.instance);
                self.interrupts
                    .retain(|pending| pending.instance != interrupt.instance);
                Ok(Resolution::Settled)
            }
        }
    }

    /// Remove an instance in any state, returning whether it existed.
    ///
    /// This is what "stop and switch actions" is built from: unload the one that
    /// is done, then [`Session::load`] the next.
    pub fn unload(&mut self, id: InstanceId) -> bool {
        if !self.scheduler.remove(id) {
            return false;
        }
        self.pending.remove(&id);
        self.interrupts.retain(|pending| pending.instance != id);
        true
    }

    /// Silence or restore an instance's contribution to the command merge.
    ///
    /// A silenced instance keeps running, keeps its published vector and stays
    /// adjudicable; it simply stops being merged, so the body holds the last
    /// command for every muscle it no longer claims. That is the non-terminal
    /// "stop where you are" an arbiter needs while it is still deciding.
    ///
    /// Silence is explicit and persistent: only this method (or [`Session::unload`])
    /// clears it. Returning to the patch on `Continue` is a decision for the
    /// caller, not a side effect of the verdict.
    ///
    /// Returns whether the instance exists.
    pub fn set_silenced(&mut self, id: InstanceId, silenced: bool) -> bool {
        self.scheduler.silence(id, silenced)
    }

    pub fn set_max_ticks_per_frame(&mut self, ticks: u32) {
        self.max_ticks_per_frame = ticks.max(1);
    }

    fn sample(&mut self) -> Result<(), BackendError> {
        let mut snapshot = Snapshot {
            f: &mut self.rig_f,
            i: &mut self.rig_i,
            muscles: &mut self.rig_muscles,
        };
        self.backend.sample(&mut snapshot)
    }
}
