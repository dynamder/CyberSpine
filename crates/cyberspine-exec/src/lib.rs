//! The execution core: coroutine state, the `resume` loop, fuel and `WAIT`
//! (`docs/exec.md`).
//!
//! `#![no_std]` with only `alloc`: this is the half that runs on the device. It
//! depends on `isa` and `binfmt` and never on a platform; the assembler depends
//! on neither of those plus this, and the host is the only layer above it.

#![no_std]

extern crate alloc;

pub mod coroutine;
pub mod registers;

pub use coroutine::{
    Coroutine, Fault, InterruptError, MuscleCommand, PendingInterrupt, SensorsView, Status, Step,
};
pub use cyberspine_id::InstanceId;
