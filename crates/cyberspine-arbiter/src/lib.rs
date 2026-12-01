//! Adjudicators: the host's second plugin boundary (`docs/interrupt.md` §7).
//!
//! An [`Arbiter`] turns one [`InterruptEvent`] into a stream of [`Ruling`]s that
//! ends with exactly one [`Completion::Finished`]. How many rounds that takes,
//! and what happens between them, is the arbiter's own policy: a fallback rule
//! and an LLM are two rounds of the same stream, not two host features.
//!
//! # Two orthogonal axes
//!
//! A ruling does two independent things. [`Operation`]s shape the world around
//! the interrupt — load an instance, stop one, silence one. [`Completion`] says
//! whether the ticket's fate is decided. `Switch` is not a third completion: it
//! is [`Operation::Load`] followed by [`Operation::Stop`], which is what it
//! always was (`docs/interrupt.md` §7.1).
//!
//! The host owns the ticket and the instance state. An arbiter only sees the
//! borrowed view in [`InterruptEvent`] and answers with [`Ruling`]s, so it
//! cannot read or write an instance directly.
//!
//! Three packagings share this one trait, the same way bodies share
//! `cyberspine_runtime::Backend`: linked (implement it), dynamic library, and remote.
//! A body and an arbiter differ in what they answer, not in how they are loaded.

use core::fmt;

use cyberspine_diag::{Cause, Code};

pub use cyberspine_id::{InstanceId, TicketId};
use serde::{Deserialize, Serialize};

pub mod abi;
pub mod params;
pub mod remote;
pub mod server;
pub mod spec;
pub mod wire;

#[cfg(feature = "dylib")]
pub mod dylib;

#[cfg(feature = "export")]
pub mod export;

#[cfg(feature = "rpc")]
pub mod rpc;

pub use params::Params;
pub use remote::{RemoteArbiter, Transport};
pub use server::{Connection, Server};
pub use spec::{ArbiterSpec, SpecError};

#[cfg(feature = "rpc")]
pub use rpc::RpcArbiter;

/// One instance visible at the moment of the interrupt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceView {
    pub reference: InstanceId,
    pub action: Box<str>,
    pub layer: u16,
}

/// What the body reported at the instant of the interrupt: the owned form of the
/// VM's sensor view.
///
/// The four arrays line up with the backend's slots, not with the image's tables;
/// their names and lengths are in the [`Vocabulary`] the host hands over in
/// [`Arbiter::open`]. A `Sensors` without that vocabulary is a row of numbers.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Sensors {
    #[serde(with = "floats")]
    pub f: Vec<f32>,
    pub i: Vec<i32>,
    #[serde(with = "floats")]
    pub muscles_f: Vec<f32>,
    pub muscles_i: Vec<i32>,
}

/// The body's vocabulary: what each slot of a [`Sensors`] means.
///
/// One per session — every image of a run is bound to the same rig — so the host
/// delivers it once, when it opens the arbiter, instead of repeating it on every
/// event.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vocabulary {
    /// The f32 muscles, in read-back order (`Sensors::muscles_f`).
    pub muscles_f: Vec<Box<str>>,
    /// The i32 muscles, in read-back order (`Sensors::muscles_i`).
    pub muscles_i: Vec<Box<str>>,
    /// The backend's f32 observables, in slot order (`Sensors::f`).
    pub sensors_f: Vec<Box<str>>,
    /// The backend's i32 observables, in slot order (`Sensors::i`).
    pub sensors_i: Vec<Box<str>>,
}

/// JSON has no NaN or infinities. A float crosses as a number when it is finite
/// and as `"NaN"` / `"inf"` / `"-inf"` otherwise, which is also how `--trace`
/// spells them. MessagePack takes the same road: the spelling round-trips, and
/// the payload of a NaN was never part of the contract (`docs/isa.md` §G9).
mod floats {
    use core::fmt;

    use serde::de::{self, Deserializer, SeqAccess, Visitor};
    use serde::ser::{SerializeSeq, Serializer};

    pub fn serialize<S: Serializer>(values: &[f32], serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(values.len()))?;
        for value in values {
            seq.serialize_element(&Float(*value))?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<f32>, D::Error> {
        struct Floats;

        impl<'de> Visitor<'de> for Floats {
            type Value = Vec<f32>;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a sequence of numbers and float spellings")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut values = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(Float(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(values)
            }
        }

        deserializer.deserialize_seq(Floats)
    }

    struct Float(f32);

    impl serde::Serialize for Float {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            if self.0.is_finite() {
                serializer.serialize_f32(self.0)
            } else {
                serializer.serialize_str(spell(self.0))
            }
        }
    }

    impl<'de> serde::Deserialize<'de> for Float {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct One;

            impl<'de> Visitor<'de> for One {
                type Value = Float;

                fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                    formatter.write_str("a number, \"NaN\", \"inf\" or \"-inf\"")
                }

                fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                    Ok(Float(value as f32))
                }

                fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                    Ok(Float(value as f32))
                }

                fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                    Ok(Float(value as f32))
                }

                fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                    parse(value).map(Float).ok_or_else(|| {
                        E::invalid_value(
                            de::Unexpected::Str(value),
                            &"\"NaN\", \"inf\" or \"-inf\"",
                        )
                    })
                }
            }

            deserializer.deserialize_any(One)
        }
    }

    fn spell(value: f32) -> &'static str {
        if value.is_nan() {
            "NaN"
        } else if value.is_sign_positive() {
            "inf"
        } else {
            "-inf"
        }
    }

    fn parse(text: &str) -> Option<f32> {
        match text {
            "NaN" => Some(f32::NAN),
            "inf" => Some(f32::INFINITY),
            "-inf" => Some(f32::NEG_INFINITY),
            _ => None,
        }
    }
}

/// Everything an arbiter is allowed to know about one interrupt.
///
/// It carries an id instead of the host's ticket: the ticket cannot be built
/// outside the session, and an arbiter that could hold one could replay it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InterruptEvent {
    pub ticket: TicketId,
    /// The instance that raised the interrupt. `Stop` addresses it implicitly;
    /// `Silence` and `Restore` may name it explicitly, like any other instance.
    pub instance: InstanceId,
    /// The `INTR` instruction; the resume point is `pc + 1`.
    pub pc: usize,
    pub tick: u64,
    /// The stored reason template — a stable key for a programmatic handler.
    pub format: Box<str>,
    /// The interpolated text — what a human or an LLM reads.
    pub reason: Box<str>,
    /// The action the interrupted instance was running.
    pub action: Box<str>,
    /// Every instance visible at the moment of the interrupt.
    pub instances: Vec<InstanceView>,
    /// The action references the host could load. A hint, not an allowlist:
    /// `Load` is still validated by the host's loader.
    pub actions: Vec<Box<str>>,
    pub image_hash: [u8; 32],
    /// The body at the instant the `INTR` executed, named by the vocabulary the
    /// host passed to [`Arbiter::open`].
    pub sensors: Sensors,
}

/// An atomic operation on the world around the interrupt.
///
/// An operation never decides the ticket's fate; that is [`Completion`]'s job.
/// A completion is therefore not an operation — [`Completion::Finished`] settles
/// the ticket, and its `Resume` effect releases the interrupted instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    /// Resolve an action reference and load it as a new instance.
    ///
    /// `params` bind the image's declared inputs, overriding the host's own
    /// values for this instance only: an arbiter that found the item in the
    /// inventory loads the "use" action with the slot it found instead of asking
    /// for an action per slot (`docs/interrupt.md` §7.2).
    Load {
        action: Box<str>,
        #[serde(default, skip_serializing_if = "Params::is_empty")]
        params: Params,
    },
    /// Remove an instance. Its commands stop merging, and the body holds the
    /// last published vector (`docs/isa.md` §G10).
    Stop { instance: InstanceId },
    /// Stop merging the instance's commands. It stays alive and adjudicable;
    /// the body keeps the last command for every muscle it no longer claims.
    Silence { instance: InstanceId },
    /// Undo [`Operation::Silence`].
    Restore { instance: InstanceId },
}

impl Operation {
    /// Load `action` with no bindings of its own.
    pub fn load(action: impl Into<Box<str>>) -> Self {
        Self::Load {
            action: action.into(),
            params: Params::default(),
        }
    }

    /// Load `action` with `params` bound to its inputs.
    pub fn load_with(action: impl Into<Box<str>>, params: Params) -> Self {
        Self::Load {
            action: action.into(),
            params,
        }
    }
}

/// Whether a ruling is the last one for its ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Completion {
    /// This round did not decide. The ticket stays live; the next round may
    /// still answer it.
    Unfinished,
    /// The ticket is consumed. The host releases the interrupted instance
    /// unless the same ruling stopped it.
    Finished,
}

/// One round's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ruling {
    /// Who answered, as the arbiter names it. Observability only — never part
    /// of the replay input.
    pub source: Box<str>,
    /// What the round concluded, for the log. Observability only.
    pub note: Box<str>,
    /// Applied left to right, before the completion. Failures are reported and
    /// skipped; they never change whether the completion is applied.
    pub operations: Vec<Operation>,
    pub completion: Completion,
}

impl Ruling {
    /// A round that decides nothing and changes nothing.
    pub fn unfinished(source: impl Into<Box<str>>, note: impl Into<Box<str>>) -> Self {
        Self {
            source: source.into(),
            note: note.into(),
            operations: Vec::new(),
            completion: Completion::Unfinished,
        }
    }

    /// A round that applies `operations` and then settles the ticket.
    pub fn finished(operations: Vec<Operation>) -> Self {
        Self {
            source: Box::default(),
            note: Box::default(),
            operations,
            completion: Completion::Finished,
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.completion, Completion::Finished)
    }
}

/// One stream element: an event id and the round it answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub ticket: TicketId,
    pub ruling: Ruling,
}

/// What an arbiter has to say right now.
///
/// An empty batch is normal: it means "no round has finished yet", not "the
/// interrupt was dropped".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Batch {
    pub decisions: Vec<Decision>,
    pub failure: Option<ArbiterError>,
    /// Events this arbiter has taken and will never answer.
    ///
    /// A replay can say this — it holds the whole recording — and an arbiter
    /// wired to a live device cannot. The host settles each one with its
    /// fallback, the same way a `failure` settles everything still owed;
    /// without it a run waiting on a recording that never covered the interrupt
    /// waits forever.
    pub abandoned: Vec<TicketId>,
}

impl Batch {
    pub fn is_empty(&self) -> bool {
        self.decisions.is_empty() && self.failure.is_none() && self.abandoned.is_empty()
    }
}

impl From<Vec<Decision>> for Batch {
    fn from(decisions: Vec<Decision>) -> Self {
        Self {
            decisions,
            ..Self::default()
        }
    }
}

/// Why an arbiter stopped being able to adjudicate.
///
/// Reporting it obliges the arbiter to have synthesized `Finished(Stop)` for
/// every event it still owed an answer; the host finishes the rest.
///
/// The payload is a [`Cause`] for the same reason a body's is: the arbiter knows
/// what broke, never where in the run, and the host is the one that knows where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArbiterError {
    cause: Cause,
}

/// The code an arbiter failure gets when the arbiter does not name one.
pub const ARBITER_FAILED: Code = Code::new("arbiter.failed");

impl ArbiterError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            cause: Cause::new(ARBITER_FAILED, message),
        }
    }

    /// A failure the arbiter names with its own code (`arbiter.<what>`).
    pub fn caused(code: Code, message: impl Into<String>) -> Self {
        Self {
            cause: Cause::new(code, message),
        }
    }

    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        self.cause.help = Some(help.into());
        self
    }

    pub fn cause(&self) -> &Cause {
        &self.cause
    }
}

impl From<Cause> for ArbiterError {
    fn from(cause: Cause) -> Self {
        Self { cause }
    }
}

impl fmt::Display for ArbiterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.cause.fmt(f)
    }
}

impl std::error::Error for ArbiterError {}

/// A host's adjudicator (`docs/interrupt.md` §7.3).
///
/// The contract is a stream, not a handshake: every delivered event eventually
/// gets exactly one [`Completion::Finished`], preceded by any number of
/// [`Completion::Unfinished`] rounds. `take` returning an empty batch is a
/// normal state, so neither method may block the tick loop.
///
/// `take` is given the host's current tick. A synchronous arbiter ignores it; an
/// asynchronous one uses it for deadlines, and a replaying one uses it to
/// release each recorded round at the tick it was originally applied.
pub trait Arbiter {
    /// The body the events belong to, delivered once before the first `deliver`.
    ///
    /// The host calls this when it installs an arbiter; a remote one receives the
    /// vocabulary in its handshake instead, and the proxy's `open` is a no-op.
    /// The default keeps arbiters that only read `reason` unchanged.
    fn open(&mut self, vocabulary: Vocabulary) {
        let _ = vocabulary;
    }

    fn deliver(&mut self, event: InterruptEvent);

    fn take(&mut self, now: u64) -> Batch;
}

impl<T: Arbiter + ?Sized> Arbiter for Box<T> {
    fn open(&mut self, vocabulary: Vocabulary) {
        (**self).open(vocabulary);
    }

    fn deliver(&mut self, event: InterruptEvent) {
        (**self).deliver(event);
    }

    fn take(&mut self, now: u64) -> Batch {
        (**self).take(now)
    }
}

/// Something the host should tell the operator when the run ends.
///
/// Not an error: the run succeeded. A replay that diverged from its recording is
/// the canonical case — the arbiter knows *what* diverged and *which file*, and
/// the host decides that it is a warning and renders it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub cause: Cause,
    /// The artifact the notice is about, when the arbiter knows one.
    pub artifact: Option<Box<str>>,
}

impl Notice {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            cause: Cause::new(code, message),
            artifact: None,
        }
    }

    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        self.cause.help = Some(help.into());
        self
    }

    pub fn about(mut self, artifact: impl Into<Box<str>>) -> Self {
        self.artifact = Some(artifact.into());
        self
    }
}

/// An adjudicator that accumulates notices for the host to report.
///
/// Separate from [`Arbiter`] on purpose: adjudication is what every arbiter must
/// do, noticing is not. The host holds the notifier as its own handle, so a
/// `Box<dyn Arbiter>` never has to carry a method it will not use, and an
/// arbiter that does notice something does not force every other one to.
pub trait NoticeSource {
    /// Take what accumulated. Empty is the normal answer, and a second call is
    /// empty too: this drains, it does not read.
    fn take_notices(&mut self) -> Vec<Notice>;
}

impl<T: NoticeSource + ?Sized> NoticeSource for Box<T> {
    fn take_notices(&mut self) -> Vec<Notice> {
        (**self).take_notices()
    }
}
