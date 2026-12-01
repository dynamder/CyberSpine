//! The bytes that cross an arbiter boundary.
//!
//! An arbiter speaks the shared [`cyberspine_frame`] head under its own magic
//! (`CSPA`), so a body frame that reaches an arbiter is refused at the magic
//! instead of decoding into the wrong message.
//!
//! # The exchange
//!
//! One request brings everything the arbiter needs for a tick: the host's clock
//! and the events it delivered since the last call. One reply brings every round
//! the arbiter has to report. That makes `deliver` a local enqueue on the host
//! side and keeps a slow arbiter from blocking a tick with a second round trip.
//!
//! `Hello` is the only other exchange: it pins the protocol version and records
//! what built the arbiter, before the first event is sent.

use cyberspine_frame as frame;
pub use cyberspine_frame::{FrameError, HEADER_LEN, MAX_FRAME_LEN};
use serde::{Deserialize, Serialize};

use crate::{Decision, InterruptEvent};

/// The first four bytes of every arbiter frame.
pub const MAGIC: [u8; 4] = *b"CSPA";

/// The protocol version this crate speaks.
///
/// 3 added the per-load `params` of `Operation::Load`: an arbiter and a host
/// only agree on a ruling when both spell every operation the same way.
///
/// 4 added `Sensors` to `InterruptEvent`: events carry values in the body's slot
/// order, so an arbiter that reads them needs the name table once, before the
/// first event.
///
/// 5 makes that table the body's manifest (`Hello::rig`): a rig is the one
/// spelling of "what this body is", and the arbiter already resolves names
/// against it.
pub const VERSION: u16 = 5;

/// The largest a single `source`, `note` or action reference may be.
///
/// The frame cap already bounds the whole reply; this bounds one field, so a
/// buggy arbiter cannot make the host keep a megabyte of text per round.
pub const MAX_TEXT_LEN: usize = 4 << 10;

const PROTOCOL: frame::Protocol = frame::Protocol {
    magic: MAGIC,
    version: VERSION,
};

/// What a frame carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Hello = 1,
    Tick = 2,
    Error = 0x7f,
}

impl TryFrom<u8> for Kind {
    type Error = WireError;

    fn try_from(byte: u8) -> Result<Self, WireError> {
        Ok(match byte {
            1 => Self::Hello,
            2 => Self::Tick,
            0x7f => Self::Error,
            other => return Err(WireError::Kind(other)),
        })
    }
}

/// The host's opening frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u16,
    pub client: String,
    /// The body every event of this session belongs to, as its manifest text.
    /// A second hello with a different rig is refused: one arbiter serves one
    /// body.
    pub rig: String,
}

/// What the arbiter says about itself. Opaque to the host; worth recording next
/// to a run's decision log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    pub version: u16,
    pub build_id: String,
}

/// One tick: the host's clock and the events delivered since the last call.
///
/// `seq` makes the exchange replayable: a transport that has to retry with a
/// larger buffer re-sends the same `seq`, and the arbiter answers from its cache
/// instead of delivering the events a second time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tick {
    pub seq: u64,
    pub now: u64,
    pub events: Vec<InterruptEvent>,
}

/// The arbiter's answer to a [`Tick`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rulings {
    pub decisions: Vec<Decision>,
    /// Set when the arbiter itself gave up; the host fails the rest.
    pub failure: Option<WireCause>,
}

/// A failure reported across the boundary: the code travels with it.
///
/// The code is a string on the wire, not a `Code`: the sender is another
/// process, and its codes were minted at its compile time, not this one's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCause {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

/// A refusal, in reply to any frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub code: u16,
    message: String,
}

impl Failure {
    /// Build a refusal, capping the message so the frame always fits.
    ///
    /// A panicking arbiter's text is unbounded, and a refusal still has to
    /// become a frame the host can read.
    pub fn new(code: u16, message: impl Into<String>) -> Self {
        let mut message = message.into();
        cyberspine_plugin::server::cap_message(&mut message);
        Self { code, message }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

/// What a [`Failure`] means.
pub mod code {
    /// The frame itself was wrong: wrong kind here, wrong shape, bad ordering.
    pub const PROTOCOL: u16 = 1;
    /// The arbiter gave up on its own stream.
    pub const ARBITER: u16 = 2;
    /// The arbiter panicked while handling the request.
    pub const PANIC: u16 = 3;
}

/// A parsed frame header, with the payload still to be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub kind: Kind,
    pub len: usize,
}

/// Why a frame or payload was refused.
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("unknown frame kind {0}")]
    Kind(u8),
    #[error("the payload does not decode: {0}")]
    Decode(#[from] rmp_serde::decode::Error),
    #[error("the payload does not encode: {0}")]
    Encode(#[from] rmp_serde::encode::Error),
}

/// Encode one complete frame into `out`, replacing its contents.
pub fn encode<T: Serialize>(kind: Kind, value: &T, out: &mut Vec<u8>) -> Result<(), WireError> {
    out.clear();
    out.resize(HEADER_LEN, 0);
    rmp_serde::encode::write(out, value)?;

    let len = out.len() - HEADER_LEN;
    frame::write_header(&PROTOCOL, kind as u8, len, out)?;
    Ok(())
}

/// Read a frame header, leaving the payload to the caller.
pub fn parse_header(bytes: &[u8]) -> Result<Header, WireError> {
    let header = frame::parse_header(&PROTOCOL, bytes)?;
    Ok(Header {
        kind: Kind::try_from(header.kind)?,
        len: header.len,
    })
}

/// Split exactly one frame into its kind and payload.
pub fn split(bytes: &[u8]) -> Result<(Kind, &[u8]), WireError> {
    let (kind, payload) = frame::split(&PROTOCOL, bytes)?;
    Ok((Kind::try_from(kind)?, payload))
}

/// Decode a payload.
pub fn decode<T: serde::de::DeserializeOwned>(payload: &[u8]) -> Result<T, WireError> {
    Ok(rmp_serde::decode::from_slice(payload)?)
}

#[cfg(test)]
mod tests {
    use super::{Kind, Rulings, WireCause, decode, encode};
    use crate::{Completion, Decision, Operation, Params, Ruling, TicketId};

    #[test]
    fn a_structured_failure_survives_a_round_trip() {
        let rulings = Rulings {
            decisions: Vec::new(),
            failure: Some(WireCause {
                code: "arbiter.llm-timeout".into(),
                message: "no answer".into(),
                help: Some("raise the deadline".into()),
            }),
        };

        let mut bytes = Vec::new();
        encode(Kind::Tick, &rulings, &mut bytes).expect("the frame encodes");
        let (_, payload) = super::split(&bytes).expect("the frame splits");
        let decoded: Rulings = decode(payload).expect("the payload decodes");

        assert_eq!(decoded, rulings);
    }

    #[test]
    fn a_load_survives_the_wire_with_and_without_bindings() {
        let load = |params| Rulings {
            decisions: vec![Decision {
                ticket: TicketId::new(1),
                ruling: Ruling {
                    source: "test".into(),
                    note: Box::default(),
                    operations: vec![Operation::Load {
                        action: "use.csa".into(),
                        params,
                    }],
                    completion: Completion::Finished,
                },
            }],
            failure: None,
        };
        let bound = load(Params::from_iter([("item", "sword")]));

        for rulings in [bound.clone(), load(Params::default())] {
            let mut bytes = Vec::new();
            encode(Kind::Tick, &rulings, &mut bytes).expect("the frame encodes");
            let (_, payload) = super::split(&bytes).expect("the frame splits");
            let decoded: Rulings = decode(payload).expect("the payload decodes");
            assert_eq!(decoded, rulings, "an empty binding is not a missing one");
        }
    }
}

#[cfg(test)]
mod limits {
    use super::MAX_TEXT_LEN;

    #[test]
    fn the_documented_text_cap_is_four_kibibytes() {
        assert_eq!(MAX_TEXT_LEN, 4 << 10, "docs/interrupt.md §7");
    }
}
