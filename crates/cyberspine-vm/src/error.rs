//! Why a run did not happen or did not finish, and the exit class it maps to.

use std::io;
use std::path::PathBuf;

use cyberspine_arbiter::ArbiterError;
use cyberspine_diag::{Anchor, Code, Diagnostic, exit};
use cyberspine_run_report::Outcome;
use cyberspine_runtime::io::LoadFileError;
use cyberspine_runtime::{ActionError, BackendError, LoadError, LogError, RuntimeError, TapeError};
use thiserror::Error;

use crate::options::Feature;

#[derive(Debug, Error)]
pub enum Error {
    #[error("no image given")]
    NoImage,
    #[error("{path}: {source}")]
    Image {
        path: PathBuf,
        source: LoadFileError,
    },
    #[error("{path}: {source}")]
    Load { path: PathBuf, source: LoadError },
    #[error("the backend failed: {0}")]
    Backend(#[from] BackendError),
    #[error("the image faulted")]
    Faulted(Vec<Diagnostic>),
    #[error(
        "this `cyinevm` was built without the `{feature}` feature, so it cannot {action}\n\
         help: rebuild with `cargo build -p cyberspine-vm --features {feature}`"
    )]
    MissingFeature {
        feature: Feature,
        action: &'static str,
    },
    #[error("the trace could not be written: {0}")]
    Trace(#[from] io::Error),
    #[error("the director could not start: {0}")]
    DirectorStart(io::Error),
    #[error("the director could not write a response: {0}")]
    DirectorWrite(io::Error),
    #[error("the interrupt handler could not be installed: {0}")]
    Signal(#[from] ctrlc::Error),
    #[error("the arbiter could not be installed: {0}")]
    Arbiter(#[from] ArbiterError),
    #[error("the action directory is unusable: {0}")]
    Actions(#[from] ActionError),
    /// The decision log could not be closed, on top of whatever the run did.
    #[error("{source}")]
    Decisions {
        #[source]
        source: LogError,
        run: Option<Box<Error>>,
    },
    #[error("{output} is also an input: writing it would truncate what this run reads")]
    OutputOverwrite { output: PathBuf, input: PathBuf },
    #[error("`{first}` and `{second}` are the same file; each output needs its own path")]
    OutputConflict { first: PathBuf, second: PathBuf },
    /// The tape could not be written or read.
    #[error(transparent)]
    Tape(TapeError),
    #[error("the recording was made for {what} {recorded}, this run has {image}")]
    ReplayMismatch {
        what: &'static str,
        recorded: String,
        image: String,
    },
}

// Exit classes: the input was rejected (3), the run ended abnormally (4), or the
// environment failed (5). `docs/diagnostics.md` §6.

impl From<LogError> for Error {
    fn from(source: LogError) -> Self {
        Self::Decisions { source, run: None }
    }
}

impl From<TapeError> for Error {
    fn from(source: TapeError) -> Self {
        Self::Tape(source)
    }
}

impl From<RuntimeError> for Error {
    fn from(source: RuntimeError) -> Self {
        match source {
            RuntimeError::Backend(error) => Self::Backend(error),
            RuntimeError::Decisions(error) => Self::from(error),
            RuntimeError::Tape(error) => Self::Tape(error),
        }
    }
}

// Codes for the failures the runtime itself raises. A load failure is the
// loader's code, not one of these: `Error::Load` delegates in `diagnostics`.
const RT_NO_IMAGE: Code = Code::new("rt.no-image");
const RT_MISSING_FEATURE: Code = Code::new("rt.missing-feature");
const RT_TRACE: Code = Code::new("rt.trace-write");
const RT_DIRECTOR_START: Code = Code::new("rt.director-start");
const RT_DIRECTOR_WRITE: Code = Code::new("rt.director-write");
const RT_SIGNAL: Code = Code::new("rt.signal");
const RT_ACTIONS: Code = Code::new("rt.actions");
const RT_DECISIONS: Code = Code::new("rt.decisions");
const RT_OUTPUT_OVERWRITE: Code = Code::new("rt.output-overwrite");
const RT_OUTPUT_CONFLICT: Code = Code::new("rt.output-conflict");
const RT_TAPE: Code = Code::new("rt.tape");
const RT_REPLAY: Code = Code::new("rt.replay");

impl Error {
    /// How the CLI should exit for this failure.
    pub fn class(&self) -> u8 {
        match self {
            Self::NoImage
            | Self::Load { .. }
            | Self::OutputOverwrite { .. }
            | Self::OutputConflict { .. }
            | Self::ReplayMismatch { .. } => exit::REJECTED,
            Self::Image { source, .. } => match source {
                LoadFileError::Io { .. } => exit::ENVIRONMENT,
                LoadFileError::FileTooLarge { .. } | LoadFileError::Image(_) => exit::REJECTED,
            },
            Self::Faulted(_) => exit::FAULTED,
            _ => exit::ENVIRONMENT,
        }
    }

    /// The terminal outcome of a run that ended with this failure.
    pub fn outcome(&self) -> Outcome {
        if let Self::Decisions { run: Some(run), .. } = self {
            return run.outcome();
        }
        match self.class() {
            exit::REJECTED => Outcome::Rejected,
            exit::FAULTED => Outcome::Faulted,
            _ => Outcome::Environment,
        }
    }

    /// The failure as diagnostics.
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        match self {
            Self::Faulted(items) => items.clone(),
            Self::NoImage => vec![Diagnostic::error(RT_NO_IMAGE, "no image given")],
            Self::Image { path, source } => {
                vec![source.diagnostic(&path.display().to_string())]
            }
            Self::Load { path, source } => {
                vec![Diagnostic::of(source).at(Anchor::whole(path.display().to_string()))]
            }
            Self::Backend(error) => vec![Diagnostic::from(error.cause().clone())],
            Self::MissingFeature { feature, action } => vec![
                Diagnostic::error(
                    RT_MISSING_FEATURE,
                    format!("this `cyinevm` was built without the `{feature}` feature"),
                )
                .with_help(format!(
                    "rebuild with `cargo build -p cyberspine-vm --features {feature}` to {action}"
                )),
            ],
            Self::Trace(error) => vec![
                Diagnostic::error(RT_TRACE, error.to_string())
                    .note("the trace could not be written"),
            ],
            Self::DirectorStart(error) => vec![
                Diagnostic::error(RT_DIRECTOR_START, error.to_string())
                    .note("the director could not start"),
            ],
            Self::DirectorWrite(error) => vec![
                Diagnostic::error(RT_DIRECTOR_WRITE, error.to_string())
                    .note("the response could not be written"),
            ],
            Self::Signal(error) => vec![Diagnostic::error(
                RT_SIGNAL,
                format!("the interrupt handler could not be installed: {error}"),
            )],
            Self::Arbiter(error) => vec![Diagnostic::from(error.cause().clone())],
            Self::Actions(error) => vec![Diagnostic::error(RT_ACTIONS, error.to_string())],
            Self::Decisions { source, run } => {
                let mut items = run
                    .as_ref()
                    .map(|run| run.diagnostics())
                    .unwrap_or_default();
                items.push(Diagnostic::error(RT_DECISIONS, source.to_string()));
                items
            }
            Self::Tape(source) => vec![Diagnostic::error(RT_TAPE, source.to_string())],
            Self::OutputConflict { first, second } => vec![
                Diagnostic::error(
                    RT_OUTPUT_CONFLICT,
                    format!(
                        "`{}` and `{}` are the same file",
                        first.display(),
                        second.display()
                    ),
                )
                .with_help("choose a distinct path for each output"),
            ],
            Self::ReplayMismatch {
                what,
                recorded,
                image,
            } => vec![
                Diagnostic::error(
                    RT_REPLAY,
                    format!("the recording was made for {what} {recorded}, this run has {image}"),
                )
                .with_help("replay the image the run was recorded with"),
            ],
            Self::OutputOverwrite { output, input } => vec![
                Diagnostic::error(
                    RT_OUTPUT_OVERWRITE,
                    format!("`{}` would be truncated", output.display()),
                )
                .at(Anchor::whole(output.display().to_string()))
                .with_help(format!(
                    "`{}` is read by this run; choose another output path",
                    input.display()
                )),
            ],
        }
    }
}
