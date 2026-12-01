//! The run tape: the sensor reading of every tick and every applied ruling.
//!
//! Those two streams are the only inputs an exact replay cannot derive; commands,
//! interrupts, faults and the outcome are outputs of a pure VM. A recording is
//! one JSON document (`docs/record.md`), kept in memory and written when the run
//! ends: it is a debugging artifact for one session, not an all-day log.

use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};

use cyberspine_arbiter::{Sensors, Vocabulary};
use cyberspine_core::rig::{BoundFingerprint, Fingerprint, Name, Rig};
use cyberspine_diag::Code;
use serde::{Deserialize, Serialize};

use crate::backend::{Backend, BackendError, Shape, Snapshot};
use crate::decisions::Record as Ruling;
use crate::dummy::DummyBackend;
use crate::params::Params;
use crate::records::DecisionRecord;

/// The tape format this build reads and writes.
pub const SCHEMA: u32 = 1;

/// The tape ran out before the run did.
pub const EXHAUSTED: Code = Code::new("rt.replay-exhausted");

/// Why a tape could not be written or read.
#[derive(Debug, thiserror::Error)]
pub enum TapeError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{path}: {message}")]
    Format { path: PathBuf, message: String },
}

impl TapeError {
    fn io(path: &Path, source: std::io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            source,
        }
    }

    fn format(path: &Path, message: impl Into<String>) -> Self {
        Self::Format {
            path: path.to_path_buf(),
            message: message.into(),
        }
    }
}

/// A tape, written or read. One serde type covers both directions, so the two
/// spellings cannot drift.
///
/// The two streams are two arrays, not one tagged array: the element type says
/// which stream it belongs to, and the reading at index `i` is tick `i`.
#[derive(Serialize, Deserialize)]
pub struct Tape {
    #[serde(skip)]
    path: PathBuf,
    schema: u32,
    hz: u32,
    rig: String,
    vocabulary: Vocabulary,
    vars: Params,
    sensors: Vec<Sensors>,
    rulings: Vec<Ruling>,
}

impl Tape {
    /// A fresh tape for the run about to start; nothing touches the disk yet.
    pub fn new(
        path: &Path,
        hz: u32,
        rig: Fingerprint,
        vocabulary: &Vocabulary,
        vars: &Params,
    ) -> Self {
        Self {
            path: path.to_path_buf(),
            schema: SCHEMA,
            hz,
            rig: rig.to_string(),
            vocabulary: vocabulary.clone(),
            vars: vars.clone(),
            sensors: Vec::new(),
            rulings: Vec::new(),
        }
    }

    pub fn tick(&mut self, sensors: &Sensors) {
        self.sensors.push(sensors.clone());
    }

    pub fn ruling(&mut self, record: &DecisionRecord) {
        self.rulings.push(Ruling {
            ticket: record.ticket.get(),
            tick: record.tick,
            operations: record.operations.clone(),
            completion: record.completion,
        });
    }

    /// Write the document. A failed write is reported, unlike a `Drop` flush.
    pub fn finish(self) -> Result<(), TapeError> {
        let file = File::create(&self.path).map_err(|source| TapeError::io(&self.path, source))?;
        serde_json::to_writer(BufWriter::new(file), &self)
            .map_err(|source| TapeError::format(&self.path, source.to_string()))
    }

    /// Read a tape and check that its readings fit its vocabulary.
    pub fn open(path: &Path) -> Result<Self, TapeError> {
        let file = File::open(path).map_err(|source| TapeError::io(path, source))?;
        let mut tape: Self = serde_json::from_reader(BufReader::new(file))
            .map_err(|source| TapeError::format(path, source.to_string()))?;
        if tape.schema != SCHEMA {
            return Err(TapeError::format(
                path,
                format!(
                    "the tape speaks schema {}, this build speaks {SCHEMA}",
                    tape.schema
                ),
            ));
        }
        tape.check_readings(path)?;
        tape.path = path.to_path_buf();
        Ok(tape)
    }

    fn check_readings(&self, path: &Path) -> Result<(), TapeError> {
        let vocabulary = &self.vocabulary;
        let fits = |sensors: &Sensors| {
            sensors.f.len() == vocabulary.sensors_f.len()
                && sensors.i.len() == vocabulary.sensors_i.len()
                && sensors.muscles_f.len() == vocabulary.muscles_f.len()
                && sensors.muscles_i.len() == vocabulary.muscles_i.len()
        };
        if !self.sensors.iter().all(fits) {
            return Err(TapeError::format(
                path,
                "a reading does not match the vocabulary's shape",
            ));
        }
        Ok(())
    }

    pub fn hz(&self) -> u32 {
        self.hz
    }

    /// The recorded fingerprint, as the hex string the header carries.
    pub fn rig(&self) -> &str {
        &self.rig
    }

    pub fn vars(&self) -> &Params {
        &self.vars
    }

    /// How long the replay runs.
    pub fn ticks(&self) -> u64 {
        self.sensors.len() as u64
    }

    /// The two streams and the vocabulary they are written in.
    pub fn into_parts(self) -> (Vocabulary, Vec<Sensors>, Vec<Ruling>) {
        (self.vocabulary, self.sensors, self.rulings)
    }
}

/// The body a replay drives: recorded readings in, nothing out. It is the
/// official dummy with its readings replaced every sample, so shape, identity
/// and the `sample` contract are not re-implemented here.
pub struct ReplayBody {
    body: DummyBackend,
    sensors: std::vec::IntoIter<Sensors>,
}

impl ReplayBody {
    pub fn new(vocabulary: &Vocabulary, sensors: Vec<Sensors>) -> Self {
        Self {
            body: DummyBackend::new(placeholder(vocabulary)),
            sensors: sensors.into_iter(),
        }
    }
}

/// A rig with the vocabulary's shape. The recorded names are not needed: the
/// replay runs under `ShapeOnly`, which ignores the identity a `Rig` would mint.
fn placeholder(vocabulary: &Vocabulary) -> Rig {
    let name = |prefix: &str, index: usize| {
        Name::new(&format!("{prefix}{index}")).expect("a generated name is an identifier")
    };
    let mut rig = Rig::new("replay", 0);
    for index in 0..vocabulary.muscles_f.len() {
        rig = rig.muscle_f(name("m", index));
    }
    for index in 0..vocabulary.muscles_i.len() {
        rig = rig.muscle_i(name("n", index));
    }
    for index in 0..vocabulary.sensors_f.len() {
        rig = rig.sensor_f(name("sf", index));
    }
    for index in 0..vocabulary.sensors_i.len() {
        rig = rig.sensor_i(name("si", index));
    }
    rig
}

impl Backend for ReplayBody {
    fn fingerprint(&self) -> BoundFingerprint {
        self.body.fingerprint()
    }

    fn shape(&self) -> Shape {
        self.body.shape()
    }

    fn sample(&mut self, out: &mut Snapshot<'_>) -> Result<(), BackendError> {
        let Some(sensors) = self.sensors.next() else {
            return Err(BackendError::caused(
                EXHAUSTED,
                "the tape ended before the run did",
            ));
        };
        for (slot, value) in sensors.f.iter().enumerate() {
            self.body.set_sensor_f(slot, *value);
        }
        for (slot, value) in sensors.i.iter().enumerate() {
            self.body.set_sensor_i(slot, *value);
        }
        for (slot, value) in sensors.muscles_f.iter().enumerate() {
            self.body.set_muscle(slot, *value);
        }
        for (slot, value) in sensors.muscles_i.iter().enumerate() {
            self.body.set_muscle_i(slot, *value);
        }
        self.body.sample(out)
    }

    fn commit(
        &mut self,
        _commands: &[Option<crate::MuscleCommand>],
        _dt: f32,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    fn step(&mut self, _dt: f32) -> Result<(), BackendError> {
        Ok(())
    }
}
