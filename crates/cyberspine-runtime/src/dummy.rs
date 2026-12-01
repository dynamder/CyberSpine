//! A recording backend for tests and for the host's own test suite.
//!
//! It is not a simulator: `step` copies committed commands into the muscle
//! values and does nothing else. That is enough to check ordering, timing and
//! the command path without a physics model.

use cyberspine_core::exec::MuscleCommand;
use cyberspine_core::rig::{BoundFingerprint, MuscleType, Rig};

use crate::backend::{Backend, BackendError, Shape, Snapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Call {
    Sample,
    Commit,
    Step,
}

/// What a backend did, in order, so a test can assert the tick's shape.
pub struct DummyBackend {
    rig: Rig,
    fingerprint: BoundFingerprint,
    muscles_f: Vec<f32>,
    muscles_i: Vec<i32>,
    sensors_f: Vec<f32>,
    sensors_i: Vec<i32>,
    /// `f_slots[muscle]` is that muscle's rank among f32 muscles, if it is one.
    f_slots: Vec<Option<usize>>,
    /// The same for i32 muscles.
    i_slots: Vec<Option<usize>>,
    committed: Vec<Option<MuscleCommand>>,
    calls: Vec<Call>,
}

impl DummyBackend {
    pub fn new(rig: Rig) -> Self {
        let mut f_slots = Vec::with_capacity(rig.muscles.len());
        let mut i_slots = Vec::with_capacity(rig.muscles.len());
        let (mut f_count, mut i_count) = (0usize, 0usize);
        for muscle in &rig.muscles {
            match muscle.ty {
                MuscleType::F32 => {
                    f_slots.push(Some(f_count));
                    f_count += 1;
                    i_slots.push(None);
                }
                MuscleType::I32 => {
                    f_slots.push(None);
                    i_slots.push(Some(i_count));
                    i_count += 1;
                }
                MuscleType::String => {
                    f_slots.push(None);
                    i_slots.push(None);
                }
            }
        }
        Self {
            fingerprint: BoundFingerprint::of(&rig),
            muscles_f: vec![0.0; f_count],
            muscles_i: vec![0; i_count],
            sensors_f: vec![0.0; rig.sensors_f.len()],
            sensors_i: vec![0; rig.sensors_i.len()],
            f_slots,
            i_slots,
            committed: Vec::new(),
            calls: Vec::new(),
            rig,
        }
    }

    pub fn set_sensor_f(&mut self, index: usize, value: f32) {
        self.sensors_f[index] = value;
    }

    pub fn set_sensor_i(&mut self, index: usize, value: i32) {
        self.sensors_i[index] = value;
    }

    /// Set the `index`-th f32 muscle read-back.
    pub fn set_muscle(&mut self, index: usize, value: f32) {
        self.muscles_f[index] = value;
    }

    /// Set the `index`-th i32 muscle read-back.
    pub fn set_muscle_i(&mut self, index: usize, value: i32) {
        self.muscles_i[index] = value;
    }

    pub fn muscles(&self) -> &[f32] {
        &self.muscles_f
    }

    pub fn muscles_i(&self) -> &[i32] {
        &self.muscles_i
    }

    pub fn committed(&self) -> &[Option<MuscleCommand>] {
        &self.committed
    }

    pub fn calls(&self) -> &[Call] {
        &self.calls
    }
}

impl Backend for DummyBackend {
    fn rig(&self) -> &Rig {
        &self.rig
    }

    fn fingerprint(&self) -> BoundFingerprint {
        self.fingerprint
    }

    fn shape(&self) -> Shape {
        Shape {
            muscles_f: self.muscles_f.len(),
            muscles_i: self.muscles_i.len(),
            sensors_f: self.sensors_f.len(),
            sensors_i: self.sensors_i.len(),
        }
    }

    fn sample(&mut self, out: &mut Snapshot<'_>) -> Result<(), BackendError> {
        out.f.copy_from_slice(&self.sensors_f);
        out.i.copy_from_slice(&self.sensors_i);
        out.muscles_f.copy_from_slice(&self.muscles_f);
        out.muscles_i.copy_from_slice(&self.muscles_i);
        self.calls.push(Call::Sample);
        Ok(())
    }

    fn commit(&mut self, commands: &[Option<MuscleCommand>], _dt: f32) -> Result<(), BackendError> {
        self.committed.clear();
        self.committed.extend(commands.iter().cloned());
        self.calls.push(Call::Commit);
        Ok(())
    }

    fn step(&mut self, _dt: f32) -> Result<(), BackendError> {
        for (muscle, command) in self.committed.iter().enumerate() {
            match command {
                Some(MuscleCommand::F32(value)) => {
                    if let Some(Some(slot)) = self.f_slots.get(muscle) {
                        self.muscles_f[*slot] = *value;
                    }
                }
                Some(MuscleCommand::I32(value)) => {
                    if let Some(Some(slot)) = self.i_slots.get(muscle) {
                        self.muscles_i[*slot] = *value;
                    }
                }
                Some(MuscleCommand::Str(_)) | None => {}
            }
        }
        self.calls.push(Call::Step);
        Ok(())
    }
}
