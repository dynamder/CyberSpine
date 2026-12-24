//! Parsing a rig manifest.
//!
//! The grammar of a name is [`Name`]'s job, the declaration rules are
//! [`Rig::validate`]'s, and this module only maps JSON onto them.
//!
//! A muscle carries an explicit value type. A sensor list (`{"name": "x",
//! "len": 8}`) is expanded here, in place, into `x_0..x_7`: the flat names are
//! what the rig and the fingerprint see, and [`Manifest::sensor_lists`] keeps
//! the grouping only so the assembler can diagnose `x[9]` as an out-of-range
//! list reference instead of an unknown name.

use cyberspine_rig::{Muscle, MuscleType, Name, Rig, RigError, RigTable};
use serde::Deserialize;
use serde_json::json;
use thiserror::Error;

/// The largest list a manifest may declare.
///
/// A list is an assembler convenience, not a data structure: this bound keeps
/// one JSON number from asking the parser to allocate unbounded names.
pub const MAX_LIST_LEN: u32 = 4096;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    rig: Identity,
    muscles: Vec<RawMuscle>,
    sensors_f: Vec<RawSensor>,
    sensors_i: Vec<RawSensor>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    name: String,
    version: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMuscle {
    name: String,
    #[serde(rename = "type")]
    ty: RawMuscleType,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum RawMuscleType {
    F32,
    I32,
    String,
}

impl From<RawMuscleType> for MuscleType {
    fn from(raw: RawMuscleType) -> Self {
        match raw {
            RawMuscleType::F32 => Self::F32,
            RawMuscleType::I32 => Self::I32,
            RawMuscleType::String => Self::String,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawSensor {
    Name(String),
    List { name: String, len: u32 },
}

/// Which sensor table a list belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensorKind {
    F32,
    I32,
}

impl SensorKind {
    /// The table this kind expands into, for the assembler's diagnostics.
    pub fn rig_table(self) -> RigTable {
        match self {
            Self::F32 => RigTable::SensorsF,
            Self::I32 => RigTable::SensorsI,
        }
    }
}

/// One expanded sensor list: the base name, its type, and how many entries.
///
/// The flat names are `name_0 .. name_{len-1}`, in declaration order. This
/// record is not part of the rig identity: two manifests that list the same
/// expanded names have the same body, however they spelled the grouping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SensorList {
    pub name: Name,
    pub kind: SensorKind,
    pub len: u32,
}

/// A parsed manifest: the rig, plus the grouping the rig deliberately forgets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub rig: Rig,
    pub sensor_lists: Vec<SensorList>,
}

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error("the manifest is not valid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Rig(#[from] RigError),
    #[error("sensor list {name:?} has length {len}; a list must have 1..={max} entries")]
    ListLength { name: String, len: u32, max: u32 },
}

pub fn from_json(text: &str) -> Result<Manifest, ManifestError> {
    let raw: RawManifest = serde_json::from_str(text)?;

    let mut rig = Rig::new(raw.rig.name, raw.rig.version);
    rig.muscles = raw
        .muscles
        .iter()
        .enumerate()
        .map(|(index, muscle)| {
            Ok(Muscle {
                name: Name::new(&muscle.name)
                    .map_err(|_| RigError::invalid_name(RigTable::Muscles, index, &muscle.name))?,
                ty: muscle.ty.into(),
            })
        })
        .collect::<Result<Vec<_>, RigError>>()?;

    let (sensors_f, mut sensor_lists) = expand(RigTable::SensorsF, SensorKind::F32, raw.sensors_f)?;
    let (sensors_i, lists_i) = expand(RigTable::SensorsI, SensorKind::I32, raw.sensors_i)?;
    sensor_lists.extend(lists_i);
    rig.sensors_f = sensors_f;
    rig.sensors_i = sensors_i;
    rig.validate()?;
    Ok(Manifest { rig, sensor_lists })
}

/// The manifest text for a rig, without the sensor-list grouping: a list is an
/// assembler convenience, and its expansion is already in the rig.
pub fn to_json(rig: &Rig) -> String {
    let muscle =
        |muscle: &Muscle| json!({"name": muscle.name.as_str(), "type": type_name(muscle.ty)});
    json!({
        "rig": {"name": rig.name.as_ref(), "version": rig.version},
        "muscles": rig.muscles.iter().map(muscle).collect::<Vec<_>>(),
        "sensors_f": names(&rig.sensors_f),
        "sensors_i": names(&rig.sensors_i),
    })
    .to_string()
}

fn names(list: &[Name]) -> Vec<&str> {
    list.iter().map(Name::as_str).collect()
}

fn type_name(ty: MuscleType) -> &'static str {
    match ty {
        MuscleType::F32 => "f32",
        MuscleType::I32 => "i32",
        MuscleType::String => "string",
    }
}

fn expand(
    table: RigTable,
    kind: SensorKind,
    raw: Vec<RawSensor>,
) -> Result<(Vec<Name>, Vec<SensorList>), ManifestError> {
    let mut names = Vec::with_capacity(raw.len());
    let mut lists = Vec::new();

    for entry in raw {
        match entry {
            RawSensor::Name(text) => {
                names.push(
                    Name::new(&text)
                        .map_err(|_| RigError::invalid_name(table, names.len(), &text))?,
                );
            }
            RawSensor::List { name, len } => {
                if len == 0 || len > MAX_LIST_LEN {
                    return Err(ManifestError::ListLength {
                        name,
                        len,
                        max: MAX_LIST_LEN,
                    });
                }
                let base = Name::new(&name)
                    .map_err(|_| RigError::invalid_name(table, names.len(), &name))?;
                for index in 0..len {
                    let expanded = format!("{base}_{index}");
                    names.push(
                        Name::new(&expanded)
                            .map_err(|_| RigError::invalid_name(table, names.len(), &expanded))?,
                    );
                }
                lists.push(SensorList {
                    name: base,
                    kind,
                    len,
                });
            }
        }
    }

    Ok((names, lists))
}
