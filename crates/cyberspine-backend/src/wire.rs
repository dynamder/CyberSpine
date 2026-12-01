//! The bytes that cross a process or library boundary.
//!
//! A frame is a 12-byte header and a MessagePack payload:
//!
//! ```text
//! magic "CSPB" | version u16 | kind u8 | flags u8 = 0 | payload_len u32 | payload
//! ```
//!
//! Both integers are little-endian; the header is hand-written and frozen here.
//! The payload is a `serde` struct encoded by `rmp-serde` with structs as arrays,
//! so it is positional and a plugin in another language reads a plain list. The
//! floats are MessagePack `float32` (`0xca`) and keep their bit pattern, NaN and
//! all — a command vector has to survive the trip exactly.
//!
//! # Replies
//!
//! A reply carries its request's kind: `Sample` answers with a [`SampleReply`],
//! `Commit` and `Step` answer with an [`Ack`], `Hello` with a [`Welcome`].
//! [`Kind::Error`] is reply-only and carries a [`Failure`].
//!
//! # Canonical commands
//!
//! [`Commit`] separates values from a bitmask, and a clear bit must carry `+0.0`.
//! That gives one command vector exactly one encoding, so a recorded trace can be
//! compared or hashed without normalising it first.

use cyberspine_frame as frame;
pub use cyberspine_frame::{FrameError, HEADER_LEN, MAX_FRAME_LEN};
use cyberspine_rig::MuscleType;
use cyberspine_runtime::MuscleCommand;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The first four bytes of every body frame.
pub const MAGIC: [u8; 4] = *b"CSPB";

/// The protocol version this crate speaks. A peer that disagrees is refused
/// before a single message is interpreted.
///
/// 1 was the float-only command vector. **2** carries the three typed arrays
/// (`f`, `i`, `s`) and the split muscle read-back (`muscles_f` / `muscles_i`);
/// the C function table that carries the frames is unchanged, so the mismatch is
/// caught by the version, not by a different ABI.
pub const VERSION: u16 = 2;

/// What this protocol pins in the shared frame head.
const PROTOCOL: frame::Protocol = frame::Protocol {
    magic: MAGIC,
    version: VERSION,
};

/// The largest manifest a body may send in its [`Welcome`].
pub const MAX_RIG_JSON: usize = 64 << 10;

/// What a frame carries. It stays in the header as a byte; the payload's type is
/// implied by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Hello = 1,
    Sample = 2,
    Commit = 3,
    Step = 4,
    Error = 0x7f,
}

impl TryFrom<u8> for Kind {
    type Error = WireError;

    fn try_from(byte: u8) -> Result<Self, WireError> {
        Ok(match byte {
            1 => Self::Hello,
            2 => Self::Sample,
            3 => Self::Commit,
            4 => Self::Step,
            0x7f => Self::Error,
            other => return Err(WireError::Kind(other)),
        })
    }
}

/// The client's opening frame: its protocol version and who it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u16,
    pub client: String,
}

/// The body's answer to [`Hello`]: its identity, its rig, and what built it.
///
/// `rig` is the body's own manifest text. The host parses it, validates it and
/// derives the fingerprint itself — a 32-byte hash is never taken on faith
/// (`docs/rig.md` §4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    pub version: u16,
    pub rig: String,
    pub build_id: String,
}

/// Ask for the body's current state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    pub seq: u32,
}

/// One instant of the body: its observables, and every muscle read back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SampleReply {
    pub seq: u32,
    pub f: Vec<f32>,
    pub i: Vec<i32>,
    /// The f32 muscles' read-backs, in muscle order.
    pub muscles_f: Vec<f32>,
    /// The i32 muscles' read-backs, in muscle order.
    pub muscles_i: Vec<i32>,
}

/// Hand over this tick's merged command vector.
///
/// `mask` has one bit per muscle, least significant bit first. The three value
/// arrays are per type and in muscle order: `f` for f32 muscles, `i` for i32 and
/// `s` for string. A clear bit means "no instance published this muscle", which
/// the body must read as "keep the last command", not "release"; its canonical
/// value is `+0.0` / `0` / `""`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Commit {
    pub seq: u32,
    pub dt: f32,
    pub mask: Vec<u64>,
    pub f: Vec<f32>,
    pub i: Vec<i32>,
    pub s: Vec<String>,
}

impl Commit {
    /// Build the canonical wire form of a merged command vector.
    pub fn of(seq: u32, dt: f32, commands: &[Option<MuscleCommand>], types: &[MuscleType]) -> Self {
        let mut commit = Self {
            seq,
            dt,
            mask: Vec::new(),
            f: Vec::new(),
            i: Vec::new(),
            s: Vec::new(),
        };
        commit.fill(seq, dt, commands, types);
        commit
    }

    /// Re-fill this commit from a merged command vector, reusing its buffers.
    pub fn fill(
        &mut self,
        seq: u32,
        dt: f32,
        commands: &[Option<MuscleCommand>],
        types: &[MuscleType],
    ) {
        self.seq = seq;
        self.dt = dt;
        self.mask.clear();
        self.mask.resize(types.len().div_ceil(64), 0);
        self.f.clear();
        self.i.clear();
        self.s.clear();
        for (index, ty) in types.iter().enumerate() {
            match ty {
                MuscleType::F32 => {
                    self.f.push(match &commands[index] {
                        Some(MuscleCommand::F32(value)) => *value,
                        _ => 0.0,
                    });
                }
                MuscleType::I32 => {
                    self.i.push(match &commands[index] {
                        Some(MuscleCommand::I32(value)) => *value,
                        _ => 0,
                    });
                }
                MuscleType::String => {
                    self.s.push(match &commands[index] {
                        Some(MuscleCommand::Str(value)) => value.to_string(),
                        _ => String::new(),
                    });
                }
            }
            if commands[index].is_some() {
                self.mask[index / 64] |= 1u64 << (index % 64);
            }
        }
    }

    /// Rebuild the merged vector a body's `commit` expects.
    ///
    /// The arrays are already canonical (`validate_commit` ran), so a clear bit
    /// becomes `None` and a set bit reads the rank-th entry of its type.
    pub fn commands(&self, types: &[MuscleType]) -> Vec<Option<MuscleCommand>> {
        let mut commands = vec![None; types.len()];
        let (mut f, mut i, mut s) = (0usize, 0usize, 0usize);
        for (index, ty) in types.iter().enumerate() {
            let rank = match ty {
                MuscleType::F32 => {
                    let rank = f;
                    f += 1;
                    rank
                }
                MuscleType::I32 => {
                    let rank = i;
                    i += 1;
                    rank
                }
                MuscleType::String => {
                    let rank = s;
                    s += 1;
                    rank
                }
            };
            if !is_set(&self.mask, index) {
                continue;
            }
            commands[index] = Some(match ty {
                MuscleType::F32 => MuscleCommand::F32(self.f[rank]),
                MuscleType::I32 => MuscleCommand::I32(self.i[rank]),
                MuscleType::String => MuscleCommand::Str(self.s[rank].as_str().into()),
            });
        }
        commands
    }
}

/// Advance the body by one tick.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub seq: u32,
    pub dt: f32,
}

/// The body's "done" for a `Commit` or `Step`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    pub seq: u32,
}

/// A refusal, in reply to any frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub seq: u32,
    pub code: u16,
    message: String,
}

impl Failure {
    /// Build a refusal, capping the message so the frame always fits.
    ///
    /// The producer of the text is the body: a backend error message has no
    /// length bound, and a refusal still has to become a frame the host can
    /// read. Construction is the only way in, so no call site can forget.
    pub fn new(seq: u32, code: u16, message: impl Into<String>) -> Self {
        let mut message = message.into();
        cyberspine_plugin::server::cap_message(&mut message);
        Self { seq, code, message }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

/// The stable name of a refusal code, for the host's diagnostics.
pub fn code_name(code: u16) -> &'static str {
    match code {
        code::PROTOCOL => "backend.protocol",
        code::BODY => "backend.refused",
        code::PANIC => "backend.panic",
        _ => "backend.error",
    }
}

/// What a [`Failure`] means. The text is for a human; the code is for the caller.
pub mod code {
    /// The frame itself was wrong: wrong kind here, wrong shape, bad ordering.
    pub const PROTOCOL: u16 = 1;
    /// The body refused the call (the equivalent of `Backend::sample` returning
    /// an error).
    pub const BODY: u16 = 2;
    /// The body panicked while handling the request.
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
    #[error("the commit vector is not canonical: {0}")]
    Commit(&'static str),
}

/// Encode one complete frame into `out`, replacing its contents.
///
/// The buffer is reused: after the first call it only grows when the payload
/// does, so the steady-state tick path does not allocate here.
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
pub fn decode<T: DeserializeOwned>(payload: &[u8]) -> Result<T, WireError> {
    Ok(rmp_serde::decode::from_slice(payload)?)
}

/// Check a [`Commit`] against the body's muscle types, and its canonical form.
///
/// The types are the body's, from the handshake; only the body and the host know
/// them, so they are a parameter rather than a field that could disagree with
/// `mask`.
pub fn validate_commit(commit: &Commit, types: &[MuscleType]) -> Result<(), WireError> {
    let count = |wanted: MuscleType| types.iter().filter(|ty| **ty == wanted).count();
    let (f_count, i_count, s_count) = (
        count(MuscleType::F32),
        count(MuscleType::I32),
        count(MuscleType::String),
    );
    if commit.f.len() != f_count || commit.i.len() != i_count || commit.s.len() != s_count {
        return Err(WireError::Commit(
            "the value counts do not match the rig's muscle types",
        ));
    }
    let muscles = types.len();
    if commit.mask.len() != muscles.div_ceil(64) {
        return Err(WireError::Commit("the mask length does not match the rig"));
    }

    let (mut f, mut i, mut s) = (0usize, 0usize, 0usize);
    for (index, ty) in types.iter().enumerate() {
        let set = is_set(&commit.mask, index);
        match ty {
            MuscleType::F32 => {
                if !set && commit.f[f].to_bits() != 0 {
                    return Err(WireError::Commit(
                        "an f32 value is present under a clear mask bit",
                    ));
                }
                f += 1;
            }
            MuscleType::I32 => {
                if !set && commit.i[i] != 0 {
                    return Err(WireError::Commit(
                        "an i32 value is present under a clear mask bit",
                    ));
                }
                i += 1;
            }
            MuscleType::String => {
                if !set && !commit.s[s].is_empty() {
                    return Err(WireError::Commit(
                        "a string value is present under a clear mask bit",
                    ));
                }
                s += 1;
            }
        }
    }

    let tail = muscles % 64;
    if tail != 0 {
        let last = commit.mask.last().copied().expect("at least one word");
        if last >> tail != 0 {
            return Err(WireError::Commit("mask bits past the last muscle are set"));
        }
    }
    Ok(())
}

/// Whether `mask` has `index` set. Out-of-range indexes are clear, which is what
/// [`validate_commit`] uses after checking the length.
pub fn is_set(mask: &[u64], index: usize) -> bool {
    mask.get(index / 64)
        .is_some_and(|word| word & (1 << (index % 64)) != 0)
}
