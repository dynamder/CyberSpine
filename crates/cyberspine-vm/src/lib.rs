//! The **platform layer**: the body, the scheduler and the host-side loop.
//!
//! `cyberspine-core` is `#![no_std]` and cannot open a file, spawn anything, or
//! name `std` at all. This crate is the other side of that line: it reads `.csp`
//! images from disk, drives a [`Backend`], and owns the tickets an arbiter
//! answers.
//!
//! [`Vm`] is the only public way to load or stop an instance. A [`Scheduler`]
//! only schedules coroutines that already exist; [`Arbitration`](crate::vm::Vm)
//! turns arbiter rulings into effects the VM applies.

pub mod actions;
pub mod backend;
pub mod decisions;
pub mod dummy;
mod id;
pub mod io;
pub mod notice;
pub mod records;
pub mod report;
pub mod scheduler;
pub mod vm;

mod arbitration;

pub use actions::{ActionDirectory, ActionError, ActionResolver};
pub use backend::{Backend, BackendError, Shape, Snapshot};
pub use cyberspine_core::exec::{Coroutine, Fault, InstanceId};
pub use decisions::{Log, LogError, Record, Replay, ReplayReport};
pub use dummy::{Call, DummyBackend};
pub use notice::into_diagnostic;
pub use records::{DecisionRecord, LoadLedger, Loaded, Records};
pub use report::{Report, RoundTrace};
pub use scheduler::{DEFAULT_TRACE_CAPACITY, FaultRecord, Parked, Scheduler, TickRef, TraceIter};
pub use vm::{
    ArbiterSlot, Fallback, LoadError, Permissive, RigPolicy, ShapeOnly, Strict, Vm, VmConfig,
    VmError,
};
