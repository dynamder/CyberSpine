//! The run tape: the two streams an exact replay needs, and the body that feeds
//! them back.
//!
//! A recording is one JSON document. Its header is the run's static facts — the
//! clock, the rig's fingerprint, the body's vocabulary and the host's inputs —
//! and its `records` array is the two streams the VM cannot derive: the sensor
//! reading of every tick and every applied ruling. Commands, interrupts, faults
//! and the outcome are all outputs of a pure VM, so replaying the tape produces
//! them again instead of storing them.
//!
//! The format, and why it is this small, is `docs/record.md`.

use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use cyberspine_arbiter::{Completion, Operation, Sensors, Vocabulary};
use cyberspine_core::rig::{BoundFingerprint, Fingerprint, Name, Rig};
use serde::{Deserialize, Serialize};

use cyberspine_core::exec::MuscleCommand;

use crate::backend::{Backend, BackendError, Shape, Snapshot};
use crate::decisions;
use crate::params::Params;
use crate::records::DecisionRecord;

/// The tape format this build reads and writes.
pub const SCHEMA: u32 = 1;

/// The longest fingerprint a tape may spell.
const FINGERPRINT_TEXT: usize = 64;

/// Why a tape could not be written, read or fed back.
#[derive(Debug, thiserror::Error)]
pub enum TapeError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{path}: the record does not encode: {source}")]
    Encode {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("{path}: {message}")]
    Decode { path: PathBuf, message: String },
    #[error("{path}: the tape speaks schema {found}, this build speaks {SCHEMA}")]
    Schema { path: PathBuf, found: u32 },
    #[error("{path}: the tape's vocabulary is not a rig: {message}")]
    Vocabulary { path: PathBuf, message: String },
}

impl TapeError {
    fn io(path: &Path, source: std::io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            source,
        }
    }

    fn encode(path: &Path, source: serde_json::Error) -> Self {
        Self::Encode {
            path: path.to_path_buf(),
            source,
        }
    }

    fn decode(path: &Path, message: impl Into<String>) -> Self {
        Self::Decode {
            path: path.to_path_buf(),
            message: message.into(),
        }
    }
}

/// One record of the two streams.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Entry<'a> {
    Tick {
        tick: u64,
        sensors: &'a Sensors,
    },
    Ruling {
        ticket: u64,
        tick: u64,
        operations: &'a [Operation],
        completion: Completion,
    },
}

impl<'a> Entry<'a> {
    pub(crate) fn ruling(record: &'a decisions::Record) -> Self {
        Self::Ruling {
            ticket: record.ticket,
            tick: record.tick,
            operations: &record.operations,
            completion: record.completion,
        }
    }
}

/// A tape being written.
pub struct Tape {
    path: PathBuf,
    out: BufWriter<File>,
    records: usize,
}

impl Tape {
    /// Open `path` and write the header.
    ///
    /// The document stays open (`"records":[` is written, the closing brackets
    /// are not) so a run appends its records as it goes; half a document is what
    /// an interrupted recording is.
    pub fn create(
        path: &Path,
        hz: u32,
        rig: Fingerprint,
        vocabulary: &Vocabulary,
        vars: &Params,
    ) -> Result<Self, TapeError> {
        let file = File::create(path).map_err(|source| TapeError::io(path, source))?;
        let mut out = BufWriter::new(file);

        write!(
            out,
            "{{\"schema\":{SCHEMA},\"hz\":{hz},\"rig\":\"{rig}\",\"vocabulary\":"
        )
        .map_err(|source| TapeError::io(path, source))?;
        serde_json::to_writer(&mut out, vocabulary)
            .map_err(|source| TapeError::encode(path, source))?;
        out.write_all(b",\"vars\":")
            .map_err(|source| TapeError::io(path, source))?;
        serde_json::to_writer(&mut out, vars).map_err(|source| TapeError::encode(path, source))?;
        out.write_all(b",\"records\":[")
            .map_err(|source| TapeError::io(path, source))?;

        Ok(Self {
            path: path.to_path_buf(),
            out,
            records: 0,
        })
    }

    /// Append one tick's reading.
    pub fn tick(&mut self, tick: u64, sensors: &Sensors) -> Result<(), TapeError> {
        self.record(&Entry::Tick { tick, sensors })
    }

    /// Append one applied ruling.
    pub fn ruling(&mut self, record: &DecisionRecord) -> Result<(), TapeError> {
        let entry = Entry::Ruling {
            ticket: record.ticket.get(),
            tick: record.tick,
            operations: &record.operations,
            completion: record.completion,
        };
        self.record(&entry)
    }

    fn record(&mut self, entry: &Entry<'_>) -> Result<(), TapeError> {
        if self.records > 0 {
            self.out
                .write_all(b",")
                .map_err(|source| TapeError::io(&self.path, source))?;
        }
        serde_json::to_writer(&mut self.out, entry)
            .map_err(|source| TapeError::encode(&self.path, source))?;
        self.records += 1;
        Ok(())
    }

    /// Close the document and flush it.
    ///
    /// A `BufWriter` flushed in `Drop` cannot report a full disk, so the tape is
    /// closed explicitly, for the same reason the decision log is.
    pub fn finish(mut self) -> Result<(), TapeError> {
        self.out
            .write_all(b"]}")
            .map_err(|source| TapeError::io(&self.path, source))?;
        self.out
            .flush()
            .map_err(|source| TapeError::io(&self.path, source))?;
        self.out
            .into_inner()
            .map(|_| ())
            .map_err(|error| TapeError::io(&self.path, error.into_error()))
    }
}

/// A tape that has been read.
#[derive(Debug)]
pub struct Recording {
    path: PathBuf,
    hz: u32,
    rig: Fingerprint,
    vocabulary: Vocabulary,
    vars: Params,
    ticks: Vec<TickRecord>,
    rulings: Vec<decisions::Record>,
}

/// One tick of the sensor stream, read back.
#[derive(Debug, Clone, PartialEq)]
pub struct TickRecord {
    pub tick: u64,
    pub sensors: Sensors,
}

#[derive(Deserialize)]
struct Document {
    schema: u32,
    hz: u32,
    rig: String,
    vocabulary: Vocabulary,
    vars: Params,
    records: Vec<Stored>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Stored {
    Tick {
        tick: u64,
        sensors: Sensors,
    },
    Ruling {
        ticket: u64,
        tick: u64,
        operations: Vec<Operation>,
        completion: Completion,
    },
}

impl Recording {
    /// Read a tape and check it against this build's schema and shape.
    pub fn open(path: &Path) -> Result<Self, TapeError> {
        let mut bytes = Vec::new();
        File::open(path)
            .and_then(|mut file| file.read_to_end(&mut bytes))
            .map_err(|source| TapeError::io(path, source))?;
        let document: Document = serde_json::from_slice(&bytes)
            .map_err(|source| TapeError::decode(path, source.to_string()))?;

        if document.schema != SCHEMA {
            return Err(TapeError::Schema {
                path: path.to_path_buf(),
                found: document.schema,
            });
        }
        let rig = parse_fingerprint(&document.rig)
            .ok_or_else(|| TapeError::decode(path, "the rig is not a fingerprint"))?;

        let mut ticks = Vec::new();
        let mut rulings = Vec::new();
        for record in document.records {
            match record {
                Stored::Tick { tick, sensors } => {
                    let expected = ticks.len() as u64;
                    if tick != expected {
                        return Err(TapeError::decode(
                            path,
                            format!("tick {tick} arrived where tick {expected} was expected"),
                        ));
                    }
                    check_shape(path, &sensors, &document.vocabulary)?;
                    ticks.push(TickRecord { tick, sensors });
                }
                Stored::Ruling {
                    ticket,
                    tick,
                    operations,
                    completion,
                } => rulings.push(decisions::Record {
                    ticket,
                    tick,
                    operations,
                    completion,
                }),
            }
        }

        Ok(Self {
            path: path.to_path_buf(),
            hz: document.hz,
            rig,
            vocabulary: document.vocabulary,
            vars: document.vars,
            ticks,
            rulings,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The clock the recording ran at.
    pub fn hz(&self) -> u32 {
        self.hz
    }

    /// The body the recording was made against.
    pub fn rig(&self) -> Fingerprint {
        self.rig
    }

    pub fn vocabulary(&self) -> &Vocabulary {
        &self.vocabulary
    }

    /// The host inputs the recorded run loaded its images with.
    pub fn vars(&self) -> &Params {
        &self.vars
    }

    /// How many ticks the tape covers: the length of the replay.
    pub fn ticks(&self) -> u64 {
        self.ticks.len() as u64
    }

    pub fn into_parts(self) -> (Vec<TickRecord>, Vec<decisions::Record>, Vocabulary) {
        (self.ticks, self.rulings, self.vocabulary)
    }
}

fn check_shape(path: &Path, sensors: &Sensors, vocabulary: &Vocabulary) -> Result<(), TapeError> {
    let expected = [
        ("f", sensors.f.len(), vocabulary.sensors_f.len()),
        ("i", sensors.i.len(), vocabulary.sensors_i.len()),
        (
            "muscles_f",
            sensors.muscles_f.len(),
            vocabulary.muscles_f.len(),
        ),
        (
            "muscles_i",
            sensors.muscles_i.len(),
            vocabulary.muscles_i.len(),
        ),
    ];
    for (table, found, wanted) in expected {
        if found != wanted {
            return Err(TapeError::decode(
                path,
                format!("a tick records {found} `{table}` values, the vocabulary names {wanted}"),
            ));
        }
    }
    Ok(())
}

fn parse_fingerprint(text: &str) -> Option<Fingerprint> {
    if text.len() != FINGERPRINT_TEXT {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (index, pair) in text.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        bytes[index] = u8::try_from(high * 16 + low).ok()?;
    }
    Some(Fingerprint(bytes))
}

/// The body a replay drives: recorded readings in, nothing out.
pub struct ReplayBody {
    vocabulary: Vocabulary,
    ticks: std::vec::IntoIter<TickRecord>,
    next: u64,
    fingerprint: BoundFingerprint,
}

impl ReplayBody {
    /// Build the body a recording describes.
    ///
    /// The fingerprint cannot be the recorded one — [`BoundFingerprint`] exists
    /// so an `[u8; 32]` cannot be promoted to a body identity — so the body
    /// rebuilds a rig from the recorded vocabulary and the replay checks the
    /// recording's fingerprint against the image separately.
    pub fn new(
        path: &Path,
        vocabulary: &Vocabulary,
        ticks: Vec<TickRecord>,
    ) -> Result<Self, TapeError> {
        let rig = rig_for(path, vocabulary)?;
        Ok(Self {
            vocabulary: vocabulary.clone(),
            ticks: ticks.into_iter(),
            next: 0,
            fingerprint: BoundFingerprint::of(&rig),
        })
    }
}

fn rig_for(path: &Path, vocabulary: &Vocabulary) -> Result<Rig, TapeError> {
    let mut rig = Rig::new("replay", 0);
    for name in &vocabulary.muscles_f {
        rig = rig.muscle_f(name_of(path, name)?);
    }
    for name in &vocabulary.muscles_i {
        rig = rig.muscle_i(name_of(path, name)?);
    }
    for name in &vocabulary.sensors_f {
        rig = rig.sensor_f(name_of(path, name)?);
    }
    for name in &vocabulary.sensors_i {
        rig = rig.sensor_i(name_of(path, name)?);
    }
    rig.validate().map_err(|error| TapeError::Vocabulary {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    Ok(rig)
}

fn name_of(path: &Path, text: &str) -> Result<Name, TapeError> {
    Name::new(text).map_err(|error| TapeError::Vocabulary {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}

impl Backend for ReplayBody {
    fn fingerprint(&self) -> BoundFingerprint {
        self.fingerprint
    }

    fn shape(&self) -> Shape {
        Shape {
            muscles_f: self.vocabulary.muscles_f.len(),
            muscles_i: self.vocabulary.muscles_i.len(),
            sensors_f: self.vocabulary.sensors_f.len(),
            sensors_i: self.vocabulary.sensors_i.len(),
        }
    }

    fn sample(&mut self, out: &mut Snapshot<'_>) -> Result<(), BackendError> {
        let Some(record) = self.ticks.next() else {
            return Err(BackendError::caused(
                EXHAUSTED,
                format!(
                    "the tape ended at tick {}; the run asked for one more reading",
                    self.next
                ),
            ));
        };
        self.next += 1;
        out.f.copy_from_slice(&record.sensors.f);
        out.i.copy_from_slice(&record.sensors.i);
        out.muscles_f.copy_from_slice(&record.sensors.muscles_f);
        out.muscles_i.copy_from_slice(&record.sensors.muscles_i);
        Ok(())
    }

    fn commit(
        &mut self,
        _commands: &[Option<MuscleCommand>],
        _dt: f32,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    fn step(&mut self, _dt: f32) -> Result<(), BackendError> {
        Ok(())
    }
}

/// The tape ran out while the run still wanted readings.
pub const EXHAUSTED: cyberspine_diag::Code = cyberspine_diag::Code::new("rt.replay-exhausted");
