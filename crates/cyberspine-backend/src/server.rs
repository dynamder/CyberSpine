//! The body side of the protocol: one request frame in, one reply frame out.
//!
//! Both ways of shipping a body — the dynamic-library shim and the TCP server —
//! are thin wrappers around [`Server`], so a body behaves the same whichever way
//! it is packaged.
//!
//! The server checks its manifest against the body **once**, when it is built:
//! the two are hashed independently and a disagreement about identity or shape is
//! refused before the first tick. That is the same check the host makes at load
//! time, moved to the side that owns the body.

use serde::Serialize;

use cyberspine_manifest::from_json;
use cyberspine_rig::{BoundFingerprint, MuscleType};
use cyberspine_runtime::{Backend, BackendError, MuscleCommand, Shape, Snapshot};

pub use cyberspine_plugin::server::{Connection, Serve, panic_message};

use crate::wire::{self, Ack, Commit, Failure, Hello, Kind, Sample, Step, Welcome};

/// The wire form of [`SampleReply`](crate::wire::SampleReply), borrowing the
/// server's buffers so a tick does not clone three vectors only to encode them.
#[derive(Serialize)]
struct SampleReplyRef<'a> {
    seq: u32,
    f: &'a [f32],
    i: &'a [i32],
    muscles_f: &'a [f32],
    muscles_i: &'a [i32],
}

/// A body plus the buffers its replies are built in.
pub struct Server<B: Backend> {
    body: B,
    rig: String,
    build_id: String,
    types: Vec<MuscleType>,
    f: Vec<f32>,
    i: Vec<i32>,
    muscles_f: Vec<f32>,
    muscles_i: Vec<i32>,
    commands: Vec<Option<MuscleCommand>>,
    reply: Vec<u8>,
}

impl<B: Backend> Server<B> {
    /// Build a server for `body`, refusing a manifest that does not describe it.
    pub fn new(body: B, rig: String, build_id: String) -> Result<Self, BackendError> {
        let manifest = from_json(&rig).map_err(BackendError::new)?;
        let parsed = &manifest.rig;
        let declared = BoundFingerprint::of(parsed);
        if declared != body.fingerprint() {
            return Err(BackendError::message(format!(
                "the manifest describes rig {declared}, the body is {}",
                body.fingerprint()
            )));
        }

        let types: Vec<MuscleType> = parsed.muscles.iter().map(|muscle| muscle.ty).collect();
        let shape = Shape {
            muscles_f: types.iter().filter(|ty| **ty == MuscleType::F32).count(),
            muscles_i: types.iter().filter(|ty| **ty == MuscleType::I32).count(),
            sensors_f: parsed.sensors_f.len(),
            sensors_i: parsed.sensors_i.len(),
        };
        if shape != body.shape() {
            return Err(BackendError::message(format!(
                "the manifest describes {shape:?}, the body fills {:?}",
                body.shape()
            )));
        }

        Ok(Self {
            f: vec![0.0; shape.sensors_f],
            i: vec![0; shape.sensors_i],
            muscles_f: vec![0.0; shape.muscles_f],
            muscles_i: vec![0; shape.muscles_i],
            commands: vec![None; types.len()],
            reply: Vec::new(),
            body,
            rig,
            build_id,
            types,
        })
    }

    pub fn body(&self) -> &B {
        &self.body
    }

    pub fn body_mut(&mut self) -> &mut B {
        &mut self.body
    }

    /// Answer exactly one request frame.
    ///
    /// The returned slice is the reply frame, borrowed from the server's reusable
    /// buffer: copy it out before the next call. Every refusal — a bad frame, a
    /// body error, an unexpected kind — comes back as a `Failure` frame, so a
    /// transport never has to invent a message.
    pub fn answer(&mut self, connection: &mut Connection, request: &[u8]) -> &[u8] {
        let refusal = match wire::split(request) {
            Ok((kind, payload)) => self.dispatch(connection, kind, payload),
            Err(error) => Err(Failure::new(0, wire::code::PROTOCOL, error.to_string())),
        };

        match refusal {
            Ok(()) => &self.reply,
            Err(failure) => {
                wire::encode(Kind::Error, &failure, &mut self.reply)
                    .expect("a capped Failure is encodable");
                &self.reply
            }
        }
    }

    fn dispatch(
        &mut self,
        connection: &mut Connection,
        kind: Kind,
        payload: &[u8],
    ) -> Result<(), Failure> {
        match kind {
            Kind::Hello => {
                let hello: Hello = wire::decode(payload).map_err(protocol)?;
                if hello.version != wire::VERSION {
                    return Err(Failure::new(
                        0,
                        wire::code::PROTOCOL,
                        format!(
                            "the host speaks protocol {}, this body speaks {}",
                            hello.version,
                            wire::VERSION
                        ),
                    ));
                }
                let welcome = Welcome {
                    version: wire::VERSION,
                    rig: self.rig.clone(),
                    build_id: self.build_id.clone(),
                };
                wire::encode(Kind::Hello, &welcome, &mut self.reply).map_err(protocol)
            }

            Kind::Sample => {
                let request: Sample = wire::decode(payload).map_err(protocol)?;
                if connection.is_repeated(u64::from(request.seq)) {
                    return Ok(());
                }
                let mut snapshot = Snapshot {
                    f: &mut self.f,
                    i: &mut self.i,
                    muscles_f: &mut self.muscles_f,
                    muscles_i: &mut self.muscles_i,
                };
                self.body
                    .sample(&mut snapshot)
                    .map_err(|error| refused(request.seq, error))?;

                let reply = SampleReplyRef {
                    seq: request.seq,
                    f: &self.f,
                    i: &self.i,
                    muscles_f: &self.muscles_f,
                    muscles_i: &self.muscles_i,
                };
                wire::encode(Kind::Sample, &reply, &mut self.reply).map_err(protocol)?;
                connection.commit(u64::from(request.seq));
                Ok(())
            }

            Kind::Commit => {
                let request: Commit = wire::decode(payload).map_err(protocol)?;
                if connection.is_repeated(u64::from(request.seq)) {
                    return Ok(());
                }
                wire::validate_commit(&request, &self.types).map_err(protocol)?;
                self.commands = request.commands(&self.types);
                self.body
                    .commit(&self.commands, request.dt)
                    .map_err(|error| refused(request.seq, error))?;
                wire::encode(Kind::Commit, &Ack { seq: request.seq }, &mut self.reply)
                    .map_err(protocol)?;
                connection.commit(u64::from(request.seq));
                Ok(())
            }

            Kind::Step => {
                let request: Step = wire::decode(payload).map_err(protocol)?;
                if connection.is_repeated(u64::from(request.seq)) {
                    return Ok(());
                }
                self.body
                    .step(request.dt)
                    .map_err(|error| refused(request.seq, error))?;
                wire::encode(Kind::Step, &Ack { seq: request.seq }, &mut self.reply)
                    .map_err(protocol)?;
                connection.commit(u64::from(request.seq));
                Ok(())
            }

            Kind::Error => Err(Failure::new(
                0,
                wire::code::PROTOCOL,
                "a Failure is a reply, not a request",
            )),
        }
    }
}

impl<B: Backend + Send + 'static> Serve for Server<B> {
    fn reply(&mut self, connection: &mut Connection, request: &[u8]) -> Vec<u8> {
        self.answer(connection, request).to_vec()
    }

    fn panic_reply(&mut self, message: &str) -> Vec<u8> {
        let failure = Failure::new(0, wire::code::PANIC, message);
        let mut reply = Vec::new();
        wire::encode(Kind::Error, &failure, &mut reply)
            .expect("a capped panic failure is encodable");
        reply
    }
}

fn protocol(error: wire::WireError) -> Failure {
    Failure::new(0, wire::code::PROTOCOL, error.to_string())
}

fn refused(seq: u32, error: BackendError) -> Failure {
    Failure::new(seq, wire::code::BODY, error.to_string())
}
