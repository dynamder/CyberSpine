//! Scheduling of the coroutines that already exist (`docs/isa.md` §8.4).
//!
//! A `Scheduler` owns the clock, the coroutines and the command merge. It has no
//! body, no sensor buffers and no ticket table: the caller samples the body,
//! hands over a frozen [`SensorsView`], and answers whatever park it reports.

use std::collections::HashSet;

use cyberspine_core::binfmt::input::ResolvedInputs;
use cyberspine_core::binfmt::load::VerifiedImage;
use cyberspine_core::exec::{
    Coroutine, Fault, InstanceId, InterruptError, MuscleCommand, SensorsView, Status, Step,
};
use cyberspine_core::isa::clock::Hz;

use crate::id::IdSource;

/// How many one-tick command vectors a fresh trace holds.
pub const DEFAULT_TRACE_CAPACITY: usize = 4096;

/// Why an instance is gone (`docs/isa.md` §G12).
///
/// Removal is silent by nature — the instance disappears — so the reason has to
/// outlive it. A fault is a bug signal, never a normal ending: it has to reach
/// the caller instead of dying with the bookkeeping that drops the instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaultRecord {
    pub instance: InstanceId,
    pub fault: Fault,
    /// The action the instance was running, as the host named it.
    pub action: Box<str>,
    /// Where the faulting instruction came from, for a debug build.
    /// The caller resolves this against the action's directory.
    pub site: Option<SourceSite>,
}

impl FaultRecord {
    fn of(coroutine: &Coroutine, site: Option<SourceSite>) -> Self {
        Self {
            instance: coroutine.id(),
            fault: coroutine
                .fault()
                .expect("a `Faulted` coroutine always carries its fault"),
            action: coroutine.action().into(),
            site,
        }
    }
}

/// One tick's merged command vector, borrowed out of the trace ring.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TickRef<'t> {
    pub now: u64,
    pub commands: &'t [Option<MuscleCommand>],
}

/// One coroutine that parked on an interrupt during the tick.
///
/// The ticket belongs to the layer above: a `Scheduler` only says "this instance
/// parked, for this reason, at this pc".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parked {
    pub instance: InstanceId,
    pub reason: u32,
    pub pc: usize,
    pub tick: u64,
}

/// The coroutines, the clock and the merge.
pub struct Scheduler {
    coroutines: Vec<Coroutine>,
    silenced: HashSet<InstanceId>,
    faults: Vec<FaultRecord>,
    instance_ids: IdSource<InstanceId>,

    now: u64,
    dt: f32,
    hz: Hz,
    merged: Vec<Option<MuscleCommand>>,
    merge_order: Vec<usize>,

    tracing: bool,
    trace: Trace,
}

impl Scheduler {
    /// An empty scheduler for a body with `muscle_count` muscles.
    pub fn new(muscle_count: usize, hz: Hz) -> Self {
        Self {
            coroutines: Vec::new(),
            silenced: HashSet::new(),
            faults: Vec::new(),
            instance_ids: IdSource::new(),
            now: 0,
            dt: hz.dt(),
            hz,
            merged: vec![None; muscle_count],
            merge_order: Vec::new(),
            tracing: false,
            trace: Trace::new(0, muscle_count),
        }
    }

    /// Admit a coroutine whose checks have already passed.
    ///
    /// `pub(crate)` on purpose: only the owning VM decides that an image may be
    /// loaded, and only it calls this.
    pub(crate) fn insert(
        &mut self,
        image: VerifiedImage,
        action: Box<str>,
        inputs: ResolvedInputs,
    ) -> InstanceId {
        let id = self.instance_ids.issue();
        self.coroutines
            .push(Coroutine::with_inputs(id, action, image, inputs));
        self.rebuild_merge_order();
        id
    }

    /// Remove a coroutine in any state, returning whether it existed.
    pub(crate) fn remove(&mut self, id: InstanceId) -> bool {
        let before = self.coroutines.len();
        self.coroutines.retain(|coroutine| coroutine.id() != id);
        if self.coroutines.len() == before {
            return false;
        }
        self.silenced.remove(&id);
        self.rebuild_merge_order();
        true
    }

    /// Run every coroutine that is due and report the ones that parked.
    pub(crate) fn resume(&mut self, sensors: &SensorsView<'_>) -> Vec<Parked> {
        let now = self.now;
        let dt = self.dt;
        let mut parked = Vec::new();

        for coroutine in &mut self.coroutines {
            if matches!(
                coroutine.status(),
                Status::Parked | Status::Halted | Status::Faulted
            ) || coroutine.wake_at() > now
            {
                continue;
            }

            if let Step::Parked { reason, pc } = coroutine.resume(sensors, now, dt) {
                parked.push(Parked {
                    instance: coroutine.id(),
                    reason,
                    pc,
                    tick: now,
                });
            }
        }

        parked
    }

    /// Build this tick's command vector in place: `None` for every muscle no
    /// coroutine published, and nothing allocated.
    pub(crate) fn merge(&mut self) -> &[Option<MuscleCommand>] {
        self.merged.fill(None);

        for &index in &self.merge_order {
            let coroutine = &self.coroutines[index];
            // A silenced coroutine is alive and adjudicable, but unheard.
            if self.silenced.contains(&coroutine.id()) {
                continue;
            }
            // G12: a fault takes its contributions with it, in the same tick.
            if coroutine.status() == Status::Faulted {
                continue;
            }
            for (muscle, slot) in self.merged.iter_mut().enumerate() {
                if let Some(value) = coroutine.published(muscle) {
                    *slot = Some(value);
                }
            }
        }

        &self.merged
    }

    /// Record the tick, advance the clock and drop the coroutines that ended.
    pub(crate) fn end_tick(&mut self) {
        if self.tracing {
            self.trace.push(self.now, &self.merged);
        }
        self.now += 1;

        let before = self.coroutines.len();
        let mut kept = Vec::with_capacity(before);
        for coroutine in self.coroutines.drain(..) {
            match coroutine.status() {
                Status::Halted => {
                    self.silenced.remove(&coroutine.id());
                }
                Status::Faulted => {
                    let fault = coroutine
                        .fault()
                        .expect("a `Faulted` coroutine always carries its fault");
                    let site = source_of(&coroutine, fault.pc());
                    self.faults.push(FaultRecord::of(&coroutine, site));
                    self.silenced.remove(&coroutine.id());
                }
                _ => kept.push(coroutine),
            }
        }

        self.coroutines = kept;
        if self.coroutines.len() != before {
            self.rebuild_merge_order();
        }
    }

    pub fn coroutines(&self) -> &[Coroutine] {
        &self.coroutines
    }

    pub fn coroutine(&self, id: InstanceId) -> Option<&Coroutine> {
        self.coroutines
            .iter()
            .find(|coroutine| coroutine.id() == id)
    }

    pub fn now(&self) -> u64 {
        self.now
    }

    pub fn dt(&self) -> f32 {
        self.dt
    }

    pub fn hz(&self) -> Hz {
        self.hz
    }

    /// No coroutines at all — everything halted or faulted.
    pub fn is_idle(&self) -> bool {
        self.coroutines.is_empty()
    }

    /// Where instruction `pc` of `instance` came from, when its image carries a
    /// debug segment that covers it.
    pub fn source_of(&self, instance: InstanceId, pc: usize) -> Option<SourceSite> {
        source_of(self.coroutine(instance)?, pc)
    }

    pub fn is_parked(&self, instance: InstanceId, reason: u32) -> bool {
        self.coroutine(instance).is_some_and(|coroutine| {
            coroutine.status() == Status::Parked
                && coroutine
                    .interrupt()
                    .is_some_and(|pending| pending.reason == reason)
        })
    }

    pub(crate) fn resume_parked(
        &mut self,
        instance: InstanceId,
        reason: u32,
    ) -> Result<(), InterruptError> {
        let coroutine = self
            .coroutines
            .iter_mut()
            .find(|coroutine| coroutine.id() == instance)
            .ok_or(InterruptError::NotParked)?;

        if coroutine.status() != Status::Parked {
            return Err(InterruptError::NotParked);
        }

        coroutine.resume_interrupted(reason)
    }

    /// Silence or restore a coroutine's contribution to the merge.
    pub(crate) fn silence(&mut self, id: InstanceId, silenced: bool) -> bool {
        if !self.coroutines.iter().any(|coroutine| coroutine.id() == id) {
            return false;
        }
        if silenced {
            self.silenced.insert(id);
        } else {
            self.silenced.remove(&id);
        }
        true
    }

    /// Every fault since the last [`Scheduler::take_faults`], oldest first.
    pub fn faults(&self) -> &[FaultRecord] {
        &self.faults
    }

    pub fn take_faults(&mut self) -> Vec<FaultRecord> {
        core::mem::take(&mut self.faults)
    }

    pub fn set_tracing(&mut self, tracing: bool) {
        self.tracing = tracing;
        if tracing {
            if self.trace.capacity() == 0 {
                self.trace = Trace::new(DEFAULT_TRACE_CAPACITY, self.merged.len());
            }
        } else {
            self.trace.clear();
        }
    }

    pub fn tracing(&self) -> bool {
        self.tracing
    }

    pub fn set_trace_capacity(&mut self, ticks: usize) {
        self.trace = Trace::new(ticks, self.merged.len());
    }

    pub fn trace(&self) -> TraceIter<'_> {
        self.trace.iter()
    }

    pub fn trace_dropped(&self) -> u64 {
        self.trace.dropped()
    }

    fn rebuild_merge_order(&mut self) {
        self.merge_order.clear();
        self.merge_order.extend(0..self.coroutines.len());
        self.merge_order
            .sort_by_key(|&index| self.coroutines[index].layer());
    }
}

/// A fixed-capacity ring of tick records.
///
/// Commands live in one flat arena rather than a `Vec` per tick, so recording a
/// tick copies bytes and never allocates.
struct Trace {
    now: Vec<u64>,
    commands: Vec<Option<MuscleCommand>>,
    muscles: usize,
    len: usize,
    head: usize,
    dropped: u64,
}

impl Trace {
    fn new(capacity: usize, muscles: usize) -> Self {
        Self {
            now: vec![0; capacity],
            commands: vec![None; capacity * muscles],
            muscles,
            len: 0,
            head: 0,
            dropped: 0,
        }
    }

    fn capacity(&self) -> usize {
        self.now.len()
    }

    fn dropped(&self) -> u64 {
        self.dropped
    }

    fn clear(&mut self) {
        self.len = 0;
        self.head = 0;
        self.dropped = 0;
    }

    fn push(&mut self, now: u64, commands: &[Option<MuscleCommand>]) {
        let capacity = self.capacity();
        if capacity == 0 {
            self.dropped += 1;
            return;
        }
        let start = self.head * self.muscles;
        self.now[self.head] = now;
        self.commands[start..start + self.muscles].clone_from_slice(commands);
        if self.len == capacity {
            self.dropped += 1;
        } else {
            self.len += 1;
        }
        self.head = (self.head + 1) % capacity;
    }

    fn iter(&self) -> TraceIter<'_> {
        TraceIter {
            trace: self,
            index: 0,
        }
    }

    fn get(&self, index: usize) -> TickRef<'_> {
        let capacity = self.capacity();
        let oldest = (self.head + capacity - self.len) % capacity;
        let physical = (oldest + index) % capacity;
        let start = physical * self.muscles;
        TickRef {
            now: self.now[physical],
            commands: &self.commands[start..start + self.muscles],
        }
    }
}

/// The recorded ticks, oldest first.
pub struct TraceIter<'t> {
    trace: &'t Trace,
    index: usize,
}

impl<'t> Iterator for TraceIter<'t> {
    type Item = TickRef<'t>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.trace.len {
            return None;
        }
        let tick = self.trace.get(self.index);
        self.index += 1;
        Some(tick)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.trace.len - self.index;
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for TraceIter<'_> {}

/// One `pc` → source position, before the image's directory is applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSite {
    pub source: Box<str>,
    pub line: u32,
    pub column: u32,
}

fn source_of(coroutine: &Coroutine, pc: usize) -> Option<SourceSite> {
    let debug = coroutine.image().debug()?;
    let line = debug.line(pc)?;
    Some(SourceSite {
        source: debug.source().into(),
        line: line.line,
        column: u32::from(line.column),
    })
}
