//! The `cyinevm` CLI: open a body, load an image and tick them together.
//!
//! A linked body is a type-level choice (`linked::LinkedBody`); an external body
//! is a run-time choice (`BackendSpec`). Both paths meet in `session::run_session`,
//! which is why the ticking code is generic over `Backend` and `RigPolicy`
//! rather than taking a boxed body.
//!
//! The runtime lives in [`cyberspine_runtime`]; this crate is the process
//! around it.

mod arbiter;
pub mod cli;
mod director;
mod drive;
mod error;
pub mod linked;
mod open;
mod options;
mod run;
mod session;
mod trace;

pub use cli::{Args, ReportFormat};
pub use cyberspine_core::binfmt::load::VerifiedImage;
pub use error::Error;
pub use linked::{LinkedBody, Notice, Official};
pub use options::{Feature, OnInterrupt, Options, RunMode, Stop, TraceOutput};
pub use run::{run_external, run_linked};
