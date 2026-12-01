//! One coroutine: its image, state, the `resume` loop and the instruction
//! bodies (`docs/exec.md` §2–§8).

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::registers::Registers;
use cyberspine_binfmt::input::ResolvedInputs;
use cyberspine_binfmt::load::VerifiedImage;
use cyberspine_binfmt::plan::{SensorFSource, SensorISource};
use cyberspine_binfmt::reason::{ReasonView, StoredTemplate};
use cyberspine_id::InstanceId;
use cyberspine_isa::clock::{Hz, Seconds};
use cyberspine_isa::jump::jump_target_unchecked;
use cyberspine_isa::math;
use cyberspine_isa::register::RegId;
use cyberspine_isa::{Insn, OpCode, string_excite_muscle, string_excite_var};

/// One muscle's published command (`docs/isa.md` §4.10).
///
/// The variant is decided by the muscle's declared type, which the loader
/// checked against the opcode; the interpreter never inspects it. `Str` owns an
/// `Arc<str>` so the merge clones a reference count, not the text — the tick
/// path stays allocation-free.
#[derive(Debug, Clone, PartialEq)]
pub enum MuscleCommand {
    F32(f32),
    I32(i32),
    Str(Arc<str>),
}

/// The per-tick sensor snapshot, frozen for every coroutine in the tick
/// (`docs/isa.md` §G7).
///
/// `f` and `i` are the backend's packed observables, not the image's sensor
/// tables: a sensor that reads a muscle is resolved through `muscles_f` /
/// `muscles_i` instead.
pub struct SensorsView<'s> {
    pub f: &'s [f32],
    pub i: &'s [i32],
    pub muscles_f: &'s [f32],
    pub muscles_i: &'s [i32],
}

impl<'s> SensorsView<'s> {
    pub fn new(f: &'s [f32], i: &'s [i32], muscles_f: &'s [f32], muscles_i: &'s [i32]) -> Self {
        Self {
            f,
            i,
            muscles_f,
            muscles_i,
        }
    }
}

/// Where a coroutine stopped (`docs/isa.md` §8.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Suspended,
    /// Parked on an `INTR` until the host answers it (`docs/isa.md` §4.8).
    Parked,
    Halted,
    Faulted,
}

/// What one `resume` did (`docs/exec.md` §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Yielded,
    Waited {
        until: u64,
    },
    /// The coroutine is parked until the host resolves the interrupt. `pc` is
    /// the `INTR` instruction itself; the resume point is `pc + 1`.
    ///
    /// A `resume` on an already-parked coroutine returns this same step with the
    /// pending reason: nothing ran, and the host forgot to resolve it.
    Parked {
        reason: u32,
        pc: usize,
    },
    Halted,
    Faulted(Fault),
    /// The coroutine had already terminated; nothing ran.
    Dead,
}

/// `docs/isa.md` §G12: v1 has exactly one way to fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Fault {
    #[error("fuel exhausted at instruction {pc}")]
    FuelExhausted { pc: usize },
}

cyberspine_diag::codes! {
    Fault: Error {
        Self::FuelExhausted { .. } => "exec.fuel-exhausted",
    }
}

impl Fault {
    /// The instruction the coroutine stopped on. Every fault has one: a fault is
    /// reported after the instruction that could not run, so this is what a
    /// source map turns into a line.
    pub fn pc(self) -> usize {
        match self {
            Self::FuelExhausted { pc } => pc,
        }
    }
}

/// The interrupt a coroutine is parked on (`docs/isa.md` §4.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingInterrupt {
    /// Index into the image's reason table.
    pub reason: u32,
    /// The `INTR` instruction itself.
    pub pc: usize,
}

/// Why a coroutine could not be released from an interrupt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InterruptError {
    #[error("the coroutine is not parked on an interrupt")]
    NotParked,
    #[error("the coroutine is parked on reason {expected}, not {given}")]
    WrongReason { expected: u32, given: u32 },
}

/// One runtime instance: a verified image plus everything that changes while it
/// runs.
///
/// The image is owned rather than borrowed: a coroutine is the unit a host
/// loads, stops and replaces, and there is no self-reference to maintain.
pub struct Coroutine {
    id: InstanceId,
    action: Box<str>,
    image: VerifiedImage,

    pc: usize,
    regs: Registers,
    vars_f: Box<[f32]>,
    vars_i: Box<[i32]>,
    /// The per-instance string values `SEXCITE` reads (`docs/isa.md` §4.10).
    ///
    /// Built once at load from the image's texts plus the host's input values.
    /// There are no instructions that change a string at run time, so this table
    /// is immutable after construction.
    strings: Box<[Arc<str>]>,
    pending: Box<[Option<MuscleCommand>]>,
    published: Box<[Option<MuscleCommand>]>,

    wake_at: u64,
    status: Status,
    fault: Option<Fault>,
    interrupt: Option<PendingInterrupt>,
}

impl Coroutine {
    /// A firmware coroutine: id 0 and no action name, because there is no host
    /// to issue either.
    ///
    /// # Panics
    ///
    /// If the image declares a required input. There is no host to ask, so that
    /// image cannot run; use [`Coroutine::with_inputs`] where a host resolves
    /// the values.
    pub fn new(image: VerifiedImage) -> Self {
        let inputs = image
            .image()
            .resolve_inputs(|_| None)
            .expect("Coroutine::new is for input-less images; use Coroutine::with_inputs");
        Self::with_inputs(InstanceId::FIRMWARE, Box::default(), image, inputs)
    }

    /// A hosted coroutine: the id and the action name come from the host, and
    /// the input values have already been resolved against the image.
    pub fn with_inputs(
        id: InstanceId,
        action: Box<str>,
        image: VerifiedImage,
        inputs: ResolvedInputs,
    ) -> Self {
        let muscles = image.muscles().len();
        let vars_f = inputs.vars_f.into_boxed_slice();
        let vars_i = inputs.vars_i.into_boxed_slice();
        let strings = image
            .vars_s()
            .iter()
            .enumerate()
            .map(|(index, var)| match &inputs.strings[index] {
                Some(text) => Arc::from(&**text),
                None => Arc::from(image.name(var.text)),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            id,
            action,
            image,
            pc: 0,
            regs: Registers::new(),
            vars_f,
            vars_i,
            strings,
            pending: vec![None; muscles].into_boxed_slice(),
            published: vec![None; muscles].into_boxed_slice(),
            wake_at: 0,
            status: Status::Suspended,
            fault: None,
            interrupt: None,
        }
    }

    pub fn id(&self) -> InstanceId {
        self.id
    }

    pub fn action(&self) -> &str {
        &self.action
    }

    pub fn image(&self) -> &VerifiedImage {
        &self.image
    }

    pub fn layer(&self) -> u16 {
        self.image.header().layer
    }

    /// Run until the coroutine yields, waits, interrupts, halts or faults — or
    /// until the fuel for this resume is spent (`docs/exec.md` §4).
    pub fn resume(&mut self, sensors: &SensorsView<'_>, now: u64, dt: f32) -> Step {
        let (backend_f, backend_i) = self.image.plan().backend_counts();
        assert!(
            sensors.f.len() >= backend_f,
            "host contract: {} float observables sampled, {} planned",
            sensors.f.len(),
            backend_f
        );
        assert!(
            sensors.i.len() >= backend_i,
            "host contract: {} integer observables sampled, {} planned",
            sensors.i.len(),
            backend_i
        );
        assert!(
            sensors.muscles_f.len() >= self.f32_muscles(),
            "host contract: {} f32 muscle read-backs sampled, {} declared",
            sensors.muscles_f.len(),
            self.f32_muscles()
        );
        assert!(
            sensors.muscles_i.len() >= self.i32_muscles(),
            "host contract: {} i32 muscle read-backs sampled, {} declared",
            sensors.muscles_i.len(),
            self.i32_muscles()
        );
        match self.status {
            Status::Suspended => {}
            // Parked on an interrupt: the host has to answer it first
            // (`docs/isa.md` §4.8). This is not an error and not a terminal
            // state, so it gets its own answer rather than `Dead`.
            Status::Parked => {
                let pending = self
                    .interrupt
                    .expect("a parked coroutine always carries its pending interrupt");
                return Step::Parked {
                    reason: pending.reason,
                    pc: pending.pc,
                };
            }
            Status::Halted | Status::Faulted => return Step::Dead,
        }

        let mut fuel = self.image.header().fuel;
        loop {
            if fuel == 0 {
                return self.fail(Fault::FuelExhausted { pc: self.pc });
            }
            fuel -= 1;

            let insn = self.image.code()[self.pc];
            match self.exec(insn, sensors, now, dt) {
                Flow::Next => self.pc += 1,
                Flow::Jump(target) => self.pc = target,
                Flow::Yield => {
                    self.pc += 1;
                    self.status = Status::Suspended;
                    return Step::Yielded;
                }
                Flow::Wait(until) => {
                    self.pc += 1;
                    self.wake_at = until;
                    self.status = Status::Suspended;
                    return Step::Waited { until };
                }
                Flow::Interrupt(reason) => {
                    let pc = self.pc;
                    self.pc += 1;
                    self.wake_at = now;
                    self.status = Status::Parked;
                    self.interrupt = Some(PendingInterrupt { reason, pc });
                    return Step::Parked { reason, pc };
                }
                Flow::Halt => {
                    self.status = Status::Halted;
                    return Step::Halted;
                }
            }
        }
    }

    /// Release a coroutine parked on an interrupt (`docs/isa.md` §4.8).
    ///
    /// The reason must match the one the host was told about, so a host that
    /// mixes up two interrupts is refused rather than releasing the wrong one.
    pub fn resume_interrupted(&mut self, reason: u32) -> Result<(), InterruptError> {
        if self.status != Status::Parked {
            return Err(InterruptError::NotParked);
        }
        let pending = self
            .interrupt
            .expect("an `Interrupted` coroutine always carries its pending interrupt");
        if pending.reason != reason {
            return Err(InterruptError::WrongReason {
                expected: pending.reason,
                given: reason,
            });
        }
        self.interrupt = None;
        self.status = Status::Suspended;
        Ok(())
    }

    /// The interrupt this coroutine is parked on, if any.
    pub fn interrupt(&self) -> Option<PendingInterrupt> {
        self.interrupt
    }

    pub fn status(&self) -> Status {
        self.status
    }

    /// The tick at which a `WAIT` becomes runnable; the host resumes when
    /// `wake_at <= now` (`docs/exec.md` §7.2).
    pub fn wake_at(&self) -> u64 {
        self.wake_at
    }

    pub fn fault(&self) -> Option<Fault> {
        self.fault
    }

    pub fn pc(&self) -> usize {
        self.pc
    }

    pub fn muscle_count(&self) -> usize {
        self.published.len()
    }

    /// How many f32 muscles the image declares — the length of the backend's
    /// `muscles_f` read-back array.
    pub fn f32_muscles(&self) -> usize {
        self.image
            .plan()
            .f
            .iter()
            .filter(|source| matches!(source, SensorFSource::Muscle(_)))
            .count()
    }

    /// How many i32 muscles the image declares — the length of the backend's
    /// `muscles_i` read-back array.
    pub fn i32_muscles(&self) -> usize {
        self.image
            .plan()
            .i
            .iter()
            .filter(|source| matches!(source, SensorISource::Muscle(_)))
            .count()
    }

    /// The published command for one muscle, or `None` if this coroutine has
    /// never flushed a value for it (`docs/isa.md` §8.2).
    ///
    /// `None` is semantics, not an error: "this coroutine has no opinion about
    /// that muscle" is a state every merge step handles.
    ///
    /// # Panics
    ///
    /// `muscle >= self.muscle_count()`. That is a broken internal invariant, not
    /// a caller error: a `VerifiedImage` cannot address a muscle outside its own
    /// table (I5), and the host admits only images whose muscle table equals the
    /// host's scale.
    pub fn published(&self, muscle: usize) -> Option<MuscleCommand> {
        self.published[muscle].clone()
    }

    pub fn registers(&self) -> &Registers {
        &self.regs
    }

    pub fn vars_f(&self) -> &[f32] {
        &self.vars_f
    }

    pub fn vars_i(&self) -> &[i32] {
        &self.vars_i
    }

    /// Render one reason template against this frozen coroutine.
    ///
    /// The loader has already checked the template, so a parse failure here means
    /// a hand-forged image; the raw text is the honest fallback and the host never
    /// panics inside `tick`.
    pub fn render_reason(&self, reason: u32) -> Box<str> {
        let text = self.image.reason(reason as usize);
        let vars_f = self.image.vars_f().len() as u32;
        let vars_i = self.image.vars_i().len() as u32;
        let vars_s = self.image.vars_s().len() as u32;
        match StoredTemplate::parse(text, vars_f, vars_i, vars_s) {
            Ok(template) => template.render(self).into_boxed_str(),
            Err(_) => text.into(),
        }
    }

    fn fail(&mut self, fault: Fault) -> Step {
        self.status = Status::Faulted;
        self.fault = Some(fault);
        Step::Faulted(fault)
    }

    #[inline]
    fn rf(&self, id: RegId) -> f32 {
        self.regs.get_f(id)
    }

    #[inline]
    fn ri(&self, id: RegId) -> i32 {
        self.regs.get_i(id)
    }

    #[inline]
    fn wf(&mut self, id: RegId, value: f32) {
        self.regs.set_f(id, value);
    }

    #[inline]
    fn wi(&mut self, id: RegId, value: i32) {
        self.regs.set_i(id, value);
    }

    fn jump_if(&self, taken: bool, insn: Insn) -> Flow {
        if taken {
            Flow::Jump(jump_target_unchecked(self.pc, insn.imm_i32()))
        } else {
            Flow::Next
        }
    }

    fn exec(&mut self, insn: Insn, sensors: &SensorsView<'_>, now: u64, dt: f32) -> Flow {
        match insn.op {
            OpCode::Fmovi => {
                self.wf(insn.rd, f32::from_bits(insn.imm));
                Flow::Next
            }
            OpCode::Imovi => {
                self.wi(insn.rd, insn.imm_i32());
                Flow::Next
            }
            OpCode::Fmov => {
                self.wf(insn.rd, self.rf(insn.ra));
                Flow::Next
            }
            OpCode::Imov => {
                self.wi(insn.rd, self.ri(insn.ra));
                Flow::Next
            }

            OpCode::Fadd => {
                self.wf(insn.rd, self.rf(insn.ra) + self.rf(insn.rb));
                Flow::Next
            }
            OpCode::Fsub => {
                self.wf(insn.rd, self.rf(insn.ra) - self.rf(insn.rb));
                Flow::Next
            }
            OpCode::Fmul => {
                self.wf(insn.rd, self.rf(insn.ra) * self.rf(insn.rb));
                Flow::Next
            }
            OpCode::Fdiv => {
                self.wf(insn.rd, self.rf(insn.ra) / self.rf(insn.rb));
                Flow::Next
            }
            OpCode::Fmin => {
                self.wf(insn.rd, math::fmin(self.rf(insn.ra), self.rf(insn.rb)));
                Flow::Next
            }
            OpCode::Fmax => {
                self.wf(insn.rd, math::fmax(self.rf(insn.ra), self.rf(insn.rb)));
                Flow::Next
            }

            OpCode::Fneg => {
                self.wf(insn.rd, math::fneg(self.rf(insn.ra)));
                Flow::Next
            }
            OpCode::Fabs => {
                self.wf(insn.rd, math::fabs(self.rf(insn.ra)));
                Flow::Next
            }
            OpCode::Fsqrt => {
                self.wf(insn.rd, math::sqrt(self.rf(insn.ra)));
                Flow::Next
            }
            OpCode::Fsin => {
                self.wf(insn.rd, math::sin(self.rf(insn.ra)));
                Flow::Next
            }
            OpCode::Fcos => {
                self.wf(insn.rd, math::cos(self.rf(insn.ra)));
                Flow::Next
            }
            OpCode::Ffrac => {
                self.wf(insn.rd, math::frac(self.rf(insn.ra)));
                Flow::Next
            }

            OpCode::Fmadd => {
                let value = math::madd(self.rf(insn.ra), self.rf(insn.rb), self.rf(insn.rc));
                self.wf(insn.rd, value);
                Flow::Next
            }
            OpCode::Flerp => {
                let value = math::lerp(self.rf(insn.ra), self.rf(insn.rb), self.rf(insn.rc));
                self.wf(insn.rd, value);
                Flow::Next
            }
            OpCode::Fclamp => {
                let value = math::clamp(self.rf(insn.ra), self.rf(insn.rb), self.rf(insn.rc));
                self.wf(insn.rd, value);
                Flow::Next
            }

            OpCode::Iadd => {
                self.wi(insn.rd, self.ri(insn.ra).wrapping_add(self.ri(insn.rb)));
                Flow::Next
            }
            OpCode::Isub => {
                self.wi(insn.rd, self.ri(insn.ra).wrapping_sub(self.ri(insn.rb)));
                Flow::Next
            }
            OpCode::Imul => {
                self.wi(insn.rd, self.ri(insn.ra).wrapping_mul(self.ri(insn.rb)));
                Flow::Next
            }
            OpCode::Itof => {
                self.wf(insn.rd, self.ri(insn.ra) as f32);
                Flow::Next
            }
            OpCode::Ftoi => {
                self.wi(insn.rd, self.rf(insn.ra) as i32);
                Flow::Next
            }

            OpCode::Jmp => Flow::Jump(jump_target_unchecked(self.pc, insn.imm_i32())),
            OpCode::Ijz => self.jump_if(self.ri(insn.ra) == 0, insn),
            OpCode::Ijnz => self.jump_if(self.ri(insn.ra) != 0, insn),
            OpCode::Flt => self.jump_if(self.rf(insn.ra) < self.rf(insn.rb), insn),
            OpCode::Fle => self.jump_if(self.rf(insn.ra) <= self.rf(insn.rb), insn),
            OpCode::Fgt => self.jump_if(self.rf(insn.ra) > self.rf(insn.rb), insn),
            OpCode::Fge => self.jump_if(self.rf(insn.ra) >= self.rf(insn.rb), insn),
            OpCode::Ilt => self.jump_if(self.ri(insn.ra) < self.ri(insn.rb), insn),
            OpCode::Ile => self.jump_if(self.ri(insn.ra) <= self.ri(insn.rb), insn),
            OpCode::Igt => self.jump_if(self.ri(insn.ra) > self.ri(insn.rb), insn),
            OpCode::Ige => self.jump_if(self.ri(insn.ra) >= self.ri(insn.rb), insn),
            OpCode::Ieq => self.jump_if(self.ri(insn.ra) == self.ri(insn.rb), insn),
            OpCode::Ine => self.jump_if(self.ri(insn.ra) != self.ri(insn.rb), insn),

            OpCode::Fsense => {
                let value = match self.image.plan().f[insn.imm_index()] {
                    SensorFSource::Backend(observable) => sensors.f[observable],
                    SensorFSource::Muscle(muscle) => sensors.muscles_f[muscle],
                    SensorFSource::Dt => dt,
                };
                self.wf(insn.rd, value);
                Flow::Next
            }
            OpCode::Isense => {
                let value = match self.image.plan().i[insn.imm_index()] {
                    SensorISource::Backend(observable) => sensors.i[observable],
                    SensorISource::Muscle(muscle) => sensors.muscles_i[muscle],
                    SensorISource::Tick => now as i32,
                };
                self.wi(insn.rd, value);
                Flow::Next
            }

            OpCode::Yield => Flow::Yield,
            OpCode::Wait => {
                let seconds = Seconds::new(insn.imm_f32()).expect("the loader validated WAIT");
                let ticks = ceil_ticks(seconds, self.image.header().hz);
                Flow::Wait(now.saturating_add(ticks))
            }
            // The loader checked that `imm` names a reason row (I9); execution
            // only carries it out.
            OpCode::Intr => Flow::Interrupt(insn.imm),

            OpCode::Fexcite => {
                let muscle = insn.imm_index();
                let value = self.rf(insn.ra);
                self.pending[muscle] = Some(MuscleCommand::F32(value));
                Flow::Next
            }
            OpCode::Iexcite => {
                let muscle = insn.imm_index();
                let value = self.ri(insn.ra);
                self.pending[muscle] = Some(MuscleCommand::I32(value));
                Flow::Next
            }
            // The loader checked both halves of the packed immediate (I5), so
            // execution only copies the string variable's value.
            OpCode::Sexcite => {
                let muscle = string_excite_muscle(insn.imm) as usize;
                let var = string_excite_var(insn.imm) as usize;
                self.pending[muscle] = Some(MuscleCommand::Str(self.strings[var].clone()));
                Flow::Next
            }

            OpCode::Fvget => {
                let value = self.vars_f[insn.imm_index()];
                self.wf(insn.rd, value);
                Flow::Next
            }
            OpCode::Fvset => {
                let index = insn.imm_index();
                let value = self.rf(insn.ra);
                self.vars_f[index] = value;
                Flow::Next
            }
            OpCode::Ivget => {
                let value = self.vars_i[insn.imm_index()];
                self.wi(insn.rd, value);
                Flow::Next
            }
            OpCode::Ivset => {
                let index = insn.imm_index();
                let value = self.ri(insn.ra);
                self.vars_i[index] = value;
                Flow::Next
            }

            OpCode::Halt => Flow::Halt,
            OpCode::Nop => Flow::Next,
            OpCode::Flush => {
                for (published, pending) in self.published.iter_mut().zip(self.pending.iter_mut()) {
                    if let Some(command) = pending.take() {
                        *published = Some(command);
                    }
                }
                Flow::Next
            }
        }
    }
}

impl ReasonView for Coroutine {
    fn f(&self, reg: u8) -> f32 {
        self.regs.get_f(RegId::new(reg).unwrap_or(RegId::ZERO))
    }

    fn i(&self, reg: u8) -> i32 {
        self.regs.get_i(RegId::new(reg).unwrap_or(RegId::ZERO))
    }

    fn vf(&self, var: u32) -> Option<f32> {
        self.vars_f.get(var as usize).copied()
    }

    fn vi(&self, var: u32) -> Option<i32> {
        self.vars_i.get(var as usize).copied()
    }

    fn vs(&self, var: u32) -> Option<&str> {
        self.strings.get(var as usize).map(AsRef::as_ref)
    }
}

/// What an instruction body tells the loop to do — the only way `pc` moves is
/// still the loop (`docs/exec.md` §4).
enum Flow {
    Next,
    Jump(usize),
    Yield,
    Wait(u64),
    Interrupt(u32),
    Halt,
}

/// `ceil(seconds × hz)`, in f64 because a 1e-7 relative error becomes a whole
/// tick on the wrong side of the ceiling (`docs/exec.md` §7.3–§7.4).
fn ceil_ticks(seconds: Seconds, hz: Hz) -> u64 {
    let ticks = f64::from(seconds.get()) * f64::from(hz.get());
    let whole = ticks as u64;
    if ticks > whole as f64 {
        whole.saturating_add(1)
    } else {
        whole
    }
}
