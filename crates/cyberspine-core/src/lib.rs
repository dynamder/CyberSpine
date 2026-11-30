//! cyber-spine: a bytecode VM that drives real or virtual robots through one
//! uniform interface.
//!
//! This crate is the **portable half**: it is `#![no_std]` unconditionally and
//! needs only `alloc`. Everything that requires an operating system — files,
//! dynamic libraries, sockets — lives in the `cyberspine-runtime` platform layer.
//!
//! The normative documents live in `docs/`:
//!
//! The instruction set itself lives in `cyberspine-isa`, re-exported here as
//! [`isa`].
//!
//! * [`docs/isa.md`](../../../docs/isa.md) — instruction encoding and semantics,
//!   registers, the clock, the instance model.
//! * [`docs/binfmt.md`](../../../docs/binfmt.md) — the `.csp` executable-image
//!   byte layout and its load-time validation checklist.
//! * [`docs/exec.md`](../../../docs/exec.md) — the constraints the execution core
//!   must satisfy: state layout, the `resume` loop, fuel, `WAIT`.
//!
//! [`docs/asm.md`](../../../docs/asm.md) specifies the `.csa` assembly source.
//!
//! # Why there is no `std` feature
//!
//! A conditional `std` would make "this builds on a microcontroller" a per-build
//! configuration that CI can silently stop checking. Instead the crate cannot
//! name `std` at all — the platform layer depends on it, so the no_std claim is a
//! compile-time fact rather than a configuration choice.

#![no_std]

extern crate alloc;

// Every layer is its own crate now; this one is the facade that keeps the
// existing `cyberspine_core::…` paths (and the firmware and fuzz targets that
// use them) compiling. New code should name the specific crate.
pub use cyberspine_binfmt as binfmt;
pub use cyberspine_exec as exec;
pub use cyberspine_isa as isa;
pub use cyberspine_rig as rig;
