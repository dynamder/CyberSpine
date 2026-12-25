//! What a run is asked to do: mode, trace, arbiter and decision log.

use std::path::PathBuf;

use cyberspine_arbiter::ArbiterSpec;
use cyberspine_runtime::Params;

/// When a run ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Ticks(u64),
    UntilHalt,
    Never,
}

/// How the virtual clock is advanced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    RealTime(Stop),
    UnpacedTicks(u64),
}

/// What the built-in arbiter does with an interrupt, and what the VM falls back
/// to when an external arbiter is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OnInterrupt {
    Stop,
    Continue,
}

/// Where the per-tick TSV goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceOutput {
    Off,
    Stdout,
    File(PathBuf),
}

impl TraceOutput {
    pub fn file(&self) -> Option<&std::path::Path> {
        match self {
            Self::File(path) => Some(path),
            Self::Off | Self::Stdout => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub mode: RunMode,
    pub trace: TraceOutput,
    pub director: bool,
    pub quiet: bool,
    pub on_interrupt: OnInterrupt,
    /// An external arbiter; `None` selects the built-in single-round one.
    pub interrupt: Option<ArbiterSpec>,
    /// The directory an arbiter may `Load` from.
    pub actions: Option<PathBuf>,
    /// Replay a decision log instead of consulting an arbiter.
    pub replay: Option<PathBuf>,
    /// Record every applied ruling here.
    pub decisions: Option<PathBuf>,
    /// Write the run tape here.
    pub record: Option<PathBuf>,
    /// Replay a run from this tape.
    pub replay_run: Option<PathBuf>,
    /// Host-supplied input values (`--var`).
    pub params: Params,
}

/// Whether a run settles its own rulings or replays recorded ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RulingSource {
    Live,
    Replayed,
}

impl Options {
    pub fn ruling_source(&self) -> RulingSource {
        if self.replay.is_some() || self.replay_run.is_some() {
            RulingSource::Replayed
        } else {
            RulingSource::Live
        }
    }
}

/// A build capability an external backend or arbiter needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feature {
    Dylib,
    Rpc,
}

impl std::fmt::Display for Feature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Dylib => "dylib",
            Self::Rpc => "rpc",
        })
    }
}

impl Feature {
    pub(crate) fn action(self) -> &'static str {
        match self {
            Self::Dylib => "load a dynamic library",
            Self::Rpc => "connect to a remote body",
        }
    }
}
