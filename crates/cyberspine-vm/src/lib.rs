//! The `cyinevm` CLI: open a body, load an image and tick them together.
//!
//! A linked body is a type-level choice (`linked::LinkedBody`); an external body
//! is a run-time choice (`BackendSpec`). Both paths meet in `run::run_session`,
//! which is why the ticking code is generic over `Backend` and `RigPolicy`
//! rather than taking a boxed body.
//!
//! The runtime lives in [`cyberspine_runtime`]; this crate is the process
//! around it.

pub mod cli;
pub mod linked;
pub mod run;
mod trace;

pub use cli::{Args, ReportFormat};
pub use cyberspine_core::binfmt::load::VerifiedImage;
pub use linked::{LinkedBody, Notice, Official};
pub use run::{Error, Feature, OnInterrupt, Options, RunMode, Stop, run_external, run_linked};
