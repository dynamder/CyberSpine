pub mod diagnostic;
pub mod header;
pub mod lint;
pub mod text;

use std::collections::{BTreeMap, HashMap, VecDeque};

use cyberspine_core::binfmt::image::{
    FORMAT_VERSION, FixedHeader as ImageFixedHeader, ISA_VERSION, Image, SensorSource, VarFlags,
};
use cyberspine_core::binfmt::reason::{MAX_REASON_LEN, SourceTemplate, TemplateError};
use cyberspine_core::binfmt::{DebugInfo, DebugLabel, DebugLine};
use cyberspine_core::isa::clock::{Hz, Seconds};
use cyberspine_core::isa::jump::{jump_offset, jump_target};
use cyberspine_core::isa::{EXCITE_ID_LIMIT, ImmType, Insn, OpCode, RegName, string_excite};
use cyberspine_core::rig::{MuscleType, Name, Rig, RigError, is_reserved as is_reserved_name};
use cyberspine_diag::{Anchor, Diagnostic};
use smol_str::SmolStr;
use thiserror::Error;
use winnow::{Parser, combinator::trace, token::take_while};

use diagnostic::PResult;
pub use diagnostic::{AsmParseErrors, Location, ParseError, ParseErrorKind};
use header::{AsmHeader, VarDecl, VarInit, header as header_section};
pub use lint::{Warning, WarningKind, lint};
use text::{AsmInsn, AsmOperand, Located, TextItem, text as text_section};

pub type Line<'i> = &'i str;

pub(crate) fn ident<'i>(input: &mut Line<'i>) -> PResult<&'i str> {
    trace(
        "ident",
        (
            take_while(1.., |c: char| c.is_ascii_alphabetic() || c == '_'),
            take_while(0.., |c: char| c.is_ascii_alphanumeric() || c == '_'),
        ),
    )
    .take()
    .parse_next(input)
}

pub(crate) fn comments<'i>(input: &mut Line<'i>) -> PResult<()> {
    trace(
        "comments",
        ('#', take_while(0.., |c: char| c != '\n')).void(),
    )
    .parse_next(input)
}

/// The parsed source: the declaration section plus the flat instruction stream.
#[derive(Debug, Clone)]
pub struct Asm {
    pub header: AsmHeader,
    pub text: Vec<Located<TextItem>>,
}

/// Parse a whole `.csa` source. `header` owns the cursor up to `.text` (or the
/// first instruction); `text` continues from exactly there (`docs/asm.md` §2).
///
/// Both sections are attempted even when the first one fails: each one recovers
/// at line boundaries, so one source can report every independent mistake.
pub fn parse(asm_str: &str) -> Result<Asm, AsmParseErrors> {
    let mut cursor = asm_str;
    let header = header_section(&mut cursor);

    // `text()` numbers lines from its own input, which starts *after* the
    // declaration section. Shift both its errors and its item locations back
    // into file coordinates, so a generation error points at the real line.
    let header_len = asm_str.len() - cursor.len();
    let text_line_offset = asm_str[..header_len].matches('\n').count();
    let text = text_section(&mut cursor);

    match (header, text) {
        (Ok(header), Ok(mut text)) => {
            for item in &mut text {
                item.location.line += text_line_offset;
            }
            Ok(Asm { header, text })
        }
        (header, text) => {
            let mut errors = Vec::new();
            if let Err(mut section_errors) = header {
                errors.append(&mut section_errors.errors);
            }
            if let Err(mut section_errors) = text {
                for error in &mut section_errors.errors {
                    error.location.line += text_line_offset;
                }
                errors.append(&mut section_errors.errors);
            }
            errors.sort_by_key(|error| (error.location.line, error.location.column));
            Err(AsmParseErrors::new(errors))
        }
    }
}

/// Everything the assembler can reject without a backend (`docs/asm.md` §6).
#[derive(Debug, Error, PartialEq)]
pub enum ImageGenError {
    #[error("duplicate label `{label}`")]
    DuplicateLabel { label: SmolStr, location: Location },
    #[error("undefined label `{label}`")]
    UndefinedLabel { label: SmolStr, location: Location },
    #[error(
        "label `{label}` points to {index}, past the end of the code ({code_len} instructions)"
    )]
    LabelOutOfRange {
        label: SmolStr,
        index: usize,
        code_len: usize,
        location: Location,
    },
    #[error("offset {offset} leaves the code (code_len {code_len})")]
    JumpTargetOutOfRange {
        pc: usize,
        offset: i32,
        code_len: usize,
        location: Location,
    },
    #[error("jump distance does not fit an i32 offset")]
    JumpOffsetOverflow { pc: usize, location: Location },
    #[error("malformed {op:?}: expected an index operand")]
    MissingIndexOperand { op: OpCode, location: Location },
    #[error("`{name}` is declared more than once")]
    DuplicateName { name: SmolStr, location: Location },
    #[error("`{name}` is a reserved name")]
    ReservedName { name: SmolStr, location: Location },
    #[error("the rig is not usable: {0}")]
    Rig(#[from] RigError),
    #[error("`{name}` is not a muscle")]
    UnknownExciteTarget { name: SmolStr, location: Location },
    #[error("unknown float sensor `{name}`")]
    UnknownSensorF { name: SmolStr, location: Location },
    #[error("unknown integer sensor `{name}`")]
    UnknownSensorI { name: SmolStr, location: Location },
    #[error("unknown float variable `{name}`")]
    UnknownVarF { name: SmolStr, location: Location },
    #[error("unknown integer variable `{name}`")]
    UnknownVarI { name: SmolStr, location: Location },
    #[error("unknown string variable `{name}`")]
    UnknownStringVar { name: SmolStr, location: Location },
    #[error("`{name}` is a list; write `{name}[index]`")]
    ListIndexRequired { name: SmolStr, location: Location },
    #[error("list `{name}` has {len} entries; index {index} is out of range")]
    ListIndexOutOfRange {
        name: SmolStr,
        index: u32,
        len: u32,
        location: Location,
    },
    #[error("`{name}` is a {found:?} muscle, but {op:?} needs a {expected:?} one")]
    MuscleTypeMismatch {
        op: OpCode,
        name: SmolStr,
        expected: MuscleType,
        found: MuscleType,
        location: Location,
    },
    #[error("`{name}` is not a string variable")]
    NotAStringVariable { name: SmolStr, location: Location },
    #[error("the image declares {count} muscles; SEXCITE addresses at most {max}")]
    TooManyMuscles { count: usize, max: u32 },
    #[error("the image declares {count} string variables; SEXCITE addresses at most {max}")]
    TooManyStringVars { count: usize, max: u32 },
    #[error("FEXCITE is still pending here; FLUSH is missing")]
    PendingNotFlushed {
        excite_pc: usize,
        suspend_pc: usize,
        location: Location,
    },
    #[error("WAIT {seconds} is not a non-negative finite duration up to max_wait")]
    InvalidWait {
        pc: usize,
        seconds: f32,
        location: Location,
    },
    #[error("`hz` must be greater than zero")]
    ZeroHz,
    #[error("`max_wait` must be a non-negative finite f32")]
    InvalidMaxWait,
    #[error("INTR needs a quoted reason template")]
    MissingReason { location: Location },
    #[error("invalid reason template: {source}")]
    InvalidReason {
        location: Location,
        #[source]
        source: TemplateError,
    },
    #[error("the reason template is {len} bytes, above the {MAX_REASON_LEN}-byte limit")]
    ReasonTooLong { len: usize, location: Location },
    #[error("the program is too large for the format's 32-bit instruction count")]
    TooManyInstructions,
    #[error("line {line} or column {column} does not fit the debug format (line u32, column u16)")]
    LocationTooLarge { line: usize, column: usize },
    /// A mismatch between the layout pass and the emitted code. No source can
    /// cause it: it means the assembler is wrong, and the CLI says so.
    #[error("emitted {emitted} instructions, the layout says {layout}")]
    Internal { emitted: usize, layout: usize },
}

cyberspine_diag::codes! {
    ImageGenError: Error {
        Self::DuplicateLabel { .. } => "asm.duplicate-label",
        Self::UndefinedLabel { .. } => "asm.undefined-label",
        Self::LabelOutOfRange { .. } => "asm.label-out-of-range",
        Self::JumpTargetOutOfRange { .. } => "asm.jump-out-of-range",
        Self::JumpOffsetOverflow { .. } => "asm.jump-out-of-range",
        Self::MissingIndexOperand { .. } => "asm.bad-operand",
        Self::DuplicateName { .. } => "asm.duplicate-name",
        Self::ReservedName { .. } => "asm.reserved-name",
        Self::Rig(_) => "asm.rig",
        Self::UnknownExciteTarget { .. } => "asm.name-not-in-rig",
        Self::UnknownSensorF { .. } => "asm.name-not-in-rig",
        Self::UnknownSensorI { .. } => "asm.name-not-in-rig",
        Self::UnknownVarF { .. } => "asm.name-not-in-rig",
        Self::UnknownVarI { .. } => "asm.name-not-in-rig",
        Self::UnknownStringVar { .. } => "asm.name-not-in-rig",
        Self::ListIndexRequired { .. } => "asm.bad-list",
        Self::ListIndexOutOfRange { .. } => "asm.bad-list",
        Self::MuscleTypeMismatch { .. } => "asm.muscle-type",
        Self::NotAStringVariable { .. } => "asm.bad-operand",
        Self::PendingNotFlushed { .. } => "asm.pending-leak",
        Self::InvalidWait { .. } => "asm.bad-wait",
        Self::ZeroHz => "asm.bad-field",
        Self::InvalidMaxWait => "asm.bad-field",
        Self::MissingReason { .. } => "asm.bad-reason",
        Self::InvalidReason { .. } => "asm.bad-reason",
        Self::ReasonTooLong { .. } => "asm.bad-reason",
        Self::TooManyInstructions => "asm.too-large",
        Self::TooManyMuscles { .. } => "asm.too-large",
        Self::TooManyStringVars { .. } => "asm.too-large",
        Self::LocationTooLarge { .. } => "asm.too-large",
        Self::Internal { .. } => "asm.internal",
    }
}

impl ImageGenError {
    /// This error as a diagnostic, located in `file`.
    ///
    /// A field-level header error (`hz`, `max_wait`), a rig error and a size
    /// error have no single line to point at, so they name the file as a whole
    /// rather than inventing a position.
    pub fn diagnostic(&self, file: &str) -> Diagnostic {
        let anchor = match self.location() {
            Some(location) => diagnostic::anchor(file, location),
            None => Anchor::whole(file),
        };
        let diagnostic = Diagnostic::of(self).at(anchor);
        if matches!(self, Self::Internal { .. }) {
            diagnostic.note("this is an assembler bug, please report it")
        } else {
            diagnostic
        }
    }

    /// Where in the source this error belongs, when the source construct is
    /// known. Field-level header, rig and size errors have no single line to
    /// point at.
    pub fn location(&self) -> Option<Location> {
        match self {
            Self::DuplicateLabel { location, .. }
            | Self::UndefinedLabel { location, .. }
            | Self::LabelOutOfRange { location, .. }
            | Self::JumpTargetOutOfRange { location, .. }
            | Self::JumpOffsetOverflow { location, .. }
            | Self::MissingIndexOperand { location, .. }
            | Self::UnknownExciteTarget { location, .. }
            | Self::UnknownSensorF { location, .. }
            | Self::UnknownSensorI { location, .. }
            | Self::UnknownVarF { location, .. }
            | Self::UnknownVarI { location, .. }
            | Self::UnknownStringVar { location, .. }
            | Self::ListIndexRequired { location, .. }
            | Self::ListIndexOutOfRange { location, .. }
            | Self::MuscleTypeMismatch { location, .. }
            | Self::NotAStringVariable { location, .. }
            | Self::PendingNotFlushed { location, .. }
            | Self::MissingReason { location }
            | Self::InvalidReason { location, .. }
            | Self::ReasonTooLong { location, .. }
            | Self::InvalidWait { location, .. }
            | Self::DuplicateName { location, .. }
            | Self::ReservedName { location, .. } => Some(*location),
            Self::Rig(_)
            | Self::ZeroHz
            | Self::InvalidMaxWait
            | Self::TooManyInstructions
            | Self::TooManyMuscles { .. }
            | Self::TooManyStringVars { .. }
            | Self::LocationTooLarge { .. }
            | Self::Internal { .. } => None,
        }
    }
}

/// Resolve names, labels and groups against `rig`, then produce the canonical
/// `Image`.
///
/// This is the **release build**: no debug segment (`docs/asm.md` §8).
pub fn generate_image(asm: &Asm, rig: &Rig) -> Result<Image, ImageGenError> {
    generate(asm, rig, None)
}

/// The **debug build**: the same image plus a debug segment naming `source`
/// (`docs/binfmt.md` §6.7). The bytes are otherwise identical to
/// [`generate_image`]'s, so the two builds differ only by what a reader can see.
pub fn generate_image_debug(asm: &Asm, rig: &Rig, source: &str) -> Result<Image, ImageGenError> {
    generate(asm, rig, Some(source))
}

fn generate(asm: &Asm, rig: &Rig, source: Option<&str>) -> Result<Image, ImageGenError> {
    check_header(&asm.header)?;
    check_rig(rig)?;

    let symbols = Symbols::build(&asm.header, rig)?;
    if symbols.image_muscles.len() > EXCITE_ID_LIMIT as usize {
        return Err(ImageGenError::TooManyMuscles {
            count: symbols.image_muscles.len(),
            max: EXCITE_ID_LIMIT,
        });
    }
    if symbols.image_vars_s.len() > EXCITE_ID_LIMIT as usize {
        return Err(ImageGenError::TooManyStringVars {
            count: symbols.image_vars_s.len(),
            max: EXCITE_ID_LIMIT,
        });
    }
    let reasons = ReasonTable::build(&asm.text, &symbols)?;
    let layout = layout(&asm.text)?;

    let mut code = Vec::with_capacity(layout.code_len);
    let mut locations = Vec::with_capacity(layout.code_len);
    for emitted in emit(&layout, &symbols, &reasons) {
        let (insn, location) = emitted?;
        code.push(insn);
        locations.push(location);
    }
    if code.len() != layout.code_len {
        return Err(ImageGenError::Internal {
            emitted: code.len(),
            layout: layout.code_len,
        });
    }

    // The implicit `HALT` has no line of its own; if it ever becomes the site of
    // a diagnostic, the last real instruction is the closest thing to it.
    if append_trailing_halt(&mut code) {
        locations.push(
            layout
                .emissions
                .last()
                .map_or(Location::new(1, 1), |e| e.location),
        );
    }
    debug_assert_eq!(locations.len(), code.len());

    if code.len() > u32::MAX as usize {
        return Err(ImageGenError::TooManyInstructions);
    }

    check_labels(&layout.labels, code.len())?;
    check_jumps(&code, &locations)?;
    check_waits(&code, &locations, max_wait(&asm.header)?)?;
    check_pending(&code, &locations)?;

    let mut image = Image::new(code);
    *image.header_mut() = ImageFixedHeader {
        format_version: FORMAT_VERSION,
        isa_version: ISA_VERSION,
        layer: asm.header.fixed.layer,
        hz: clock_hz(&asm.header)?,
        fuel: asm.header.fixed.fuel,
        max_wait: max_wait(&asm.header)?,
        rig: rig.fingerprint(),
    };
    for (muscle, ty) in symbols.image_muscles {
        image.push_muscle_only(&muscle, ty);
    }
    for (sensor, source) in symbols.image_sensors_f {
        image.push_sensor_f(&sensor, source);
    }
    for (sensor, source) in symbols.image_sensors_i {
        image.push_sensor_i(&sensor, source);
    }
    for (var, init, flags) in symbols.image_vars_f {
        image.push_var_f(&var, init, flags);
    }
    for (var, init, flags) in symbols.image_vars_i {
        image.push_var_i(&var, init, flags);
    }
    for (var, text, flags) in symbols.image_vars_s {
        image.push_var_s(&var, &text, flags);
    }
    for reason in reasons.entries() {
        image.push_reason(reason);
    }

    if let Some(source) = source {
        let labels = layout
            .labels
            .iter()
            .map(|(name, &(pc, _))| DebugLabel {
                name: name.as_str().into(),
                pc: pc as u32,
            })
            .collect();
        let mut lines = Vec::with_capacity(locations.len());
        for location in &locations {
            lines.push(debug_line(location)?);
        }
        image.set_debug(DebugInfo::new(source, labels, lines));
    }

    Ok(image)
}

/// One `pc → source position` entry, checked against the debug format's field
/// widths rather than truncated into them.
fn debug_line(location: &Location) -> Result<DebugLine, ImageGenError> {
    let too_large = || ImageGenError::LocationTooLarge {
        line: location.line,
        column: location.column,
    };
    Ok(DebugLine {
        line: u32::try_from(location.line).map_err(|_| too_large())?,
        column: u16::try_from(location.column).map_err(|_| too_large())?,
    })
}

/// The `INTR` reason table, built before emission so every instruction can be
/// handed its index.
///
/// Interning is keyed by the **canonical** template, so two sites that resolve
/// to the same text share one row. The order is first use in the instruction
/// stream, which is what makes the table — and therefore the image hash —
/// independent of anything but the source (`docs/binfmt.md` §8).
struct ReasonTable {
    entries: Vec<String>,
    by_location: HashMap<Location, u32>,
}

impl ReasonTable {
    fn build(items: &[Located<TextItem>], symbols: &Symbols) -> Result<Self, ImageGenError> {
        let mut entries: Vec<String> = Vec::new();
        let mut by_text: HashMap<String, u32> = HashMap::new();
        let mut by_location = HashMap::new();

        for located in items {
            let TextItem::Insn(insn) = &located.item else {
                continue;
            };
            if insn.op != OpCode::Intr {
                continue;
            }
            let location = located.location;
            let source = match insn.operands.first() {
                Some(AsmOperand::Text(text)) => text,
                _ => return Err(ImageGenError::MissingReason { location }),
            };

            let canonical = SourceTemplate::parse(source)
                .map_err(|source| ImageGenError::InvalidReason { location, source })?
                .resolve_vars(
                    |name| symbols.vars_f.get(name).copied(),
                    |name| symbols.vars_i.get(name).copied(),
                    |name| symbols.vars_s.get(name).copied(),
                )
                .map_err(|source| ImageGenError::InvalidReason { location, source })?
                .canonical();
            if canonical.len() > MAX_REASON_LEN {
                return Err(ImageGenError::ReasonTooLong {
                    len: canonical.len(),
                    location,
                });
            }

            let index = *by_text.entry(canonical.clone()).or_insert_with(|| {
                let index = entries.len() as u32;
                entries.push(canonical);
                index
            });
            by_location.insert(location, index);
        }

        Ok(Self {
            entries,
            by_location,
        })
    }

    fn entries(&self) -> &[String] {
        &self.entries
    }

    fn index(&self, location: Location) -> u32 {
        self.by_location[&location]
    }
}

/// The clock rate the header declares, as the type every consumer divides by.
fn clock_hz(header: &AsmHeader) -> Result<Hz, ImageGenError> {
    Hz::new(header.fixed.clock_hz).ok_or(ImageGenError::ZeroHz)
}

fn check_header(header: &AsmHeader) -> Result<(), ImageGenError> {
    clock_hz(header)?;
    max_wait(header)?;
    Ok(())
}

fn max_wait(header: &AsmHeader) -> Result<Seconds, ImageGenError> {
    Seconds::new(header.fixed.max_wait).ok_or(ImageGenError::InvalidMaxWait)
}

/// The rig-level rules themselves live in `core::rig::Rig::validate`; this only
/// maps them into the assembler's error type. A rig built in code never passes
/// through the manifest parser, so the assembler re-checks it here.
fn check_rig(rig: &Rig) -> Result<(), ImageGenError> {
    Ok(rig.validate()?)
}

/// The name tables as name -> physical index, mirroring the on-disk order
/// (`docs/binfmt.md` §3 / §6, `docs/asm.md` §3.3): `muscles` from the rig,
/// `sensors_f` = f32 read-backs ++ rig observables ++ `dt`,
/// `sensors_i` = i32 read-backs ++ rig observables ++ `tick`, then the three var
/// tables.
///
/// The `image_*` rows are the same tables in file order, as the argument lists the
/// image builder wants: a row's name lives in the image's arena, so it cannot be
/// built here as a finished table entry.
///
/// `lists` holds only the lists declared in the *source* (`.var_f xs[4]`); a rig
/// sensor list is already expanded in the manifest, so `xs[2]` resolves by
/// textual expansion and a bad index reports an unknown name.
struct Symbols {
    muscles: HashMap<SmolStr, MuscleRef>,
    sensors_f: HashMap<SmolStr, u32>,
    sensors_i: HashMap<SmolStr, u32>,
    vars_f: HashMap<SmolStr, u32>,
    vars_i: HashMap<SmolStr, u32>,
    vars_s: HashMap<SmolStr, u32>,
    lists: HashMap<SmolStr, u32>,
    image_muscles: Vec<(Name, MuscleType)>,
    image_sensors_f: Vec<(Name, SensorSource)>,
    image_sensors_i: Vec<(Name, SensorSource)>,
    image_vars_f: Vec<(Name, f32, VarFlags)>,
    image_vars_i: Vec<(Name, i32, VarFlags)>,
    image_vars_s: Vec<(Name, String, VarFlags)>,
}

#[derive(Debug, Clone, Copy)]
struct MuscleRef {
    index: u32,
    ty: MuscleType,
}

impl Symbols {
    fn build(header: &AsmHeader, rig: &Rig) -> Result<Self, ImageGenError> {
        let mut muscles = HashMap::new();
        let mut sensors_f = HashMap::new();
        let mut sensors_i = HashMap::new();
        let mut vars_f = HashMap::new();
        let mut vars_i = HashMap::new();
        let mut vars_s = HashMap::new();
        let mut lists = HashMap::new();
        let mut declared_vars: HashMap<SmolStr, Location> = HashMap::new();

        let mut image_muscles = Vec::new();
        let mut image_sensors_f = Vec::new();
        let mut image_sensors_i = Vec::new();
        let mut image_vars_f = Vec::new();
        let mut image_vars_i = Vec::new();
        let mut image_vars_s = Vec::new();

        let mut f_rank = 0u32;
        let mut i_rank = 0u32;
        for (index, muscle) in rig.muscles.iter().enumerate() {
            let index = index as u32;
            let key = SmolStr::new(muscle.name.as_str());
            muscles.insert(
                key.clone(),
                MuscleRef {
                    index,
                    ty: muscle.ty,
                },
            );
            // binfmt.md §6.2: an f32/i32 muscle is its own read-back, at the
            // rank of its type's table; a string muscle has no read-back.
            match muscle.ty {
                MuscleType::F32 => {
                    sensors_f.insert(key, f_rank);
                    image_sensors_f.push((muscle.name.clone(), SensorSource::Muscle));
                    f_rank += 1;
                }
                MuscleType::I32 => {
                    sensors_i.insert(key, i_rank);
                    image_sensors_i.push((muscle.name.clone(), SensorSource::Muscle));
                    i_rank += 1;
                }
                MuscleType::String => {}
            }
            image_muscles.push((muscle.name.clone(), muscle.ty));
        }

        let sensor_f_base = image_sensors_f.len() as u32;
        for (offset, name) in rig.sensors_f.iter().enumerate() {
            sensors_f.insert(SmolStr::new(name.as_str()), sensor_f_base + offset as u32);
            image_sensors_f.push((name.clone(), SensorSource::Backend));
        }
        sensors_f.insert(SmolStr::new("dt"), image_sensors_f.len() as u32);
        image_sensors_f.push((builtin("dt"), SensorSource::BuiltinDt));

        let sensor_i_base = image_sensors_i.len() as u32;
        for (offset, name) in rig.sensors_i.iter().enumerate() {
            sensors_i.insert(SmolStr::new(name.as_str()), sensor_i_base + offset as u32);
            image_sensors_i.push((name.clone(), SensorSource::Backend));
        }
        sensors_i.insert(SmolStr::new("tick"), image_sensors_i.len() as u32);
        image_sensors_i.push((builtin("tick"), SensorSource::BuiltinTick));

        for declared in &header.vars_f {
            check_declarable(&declared.item.name, declared.location)?;
            for element in elements(&declared.item, declared.location, &mut lists)? {
                declare(&mut declared_vars, &element, declared.location)?;
                let index = image_vars_f.len() as u32;
                vars_f.insert(element.clone(), index);
                let (value, flags) = float_value(&declared.item.init);
                image_vars_f.push((name_of(&element), value, flags));
            }
        }

        for declared in &header.vars_i {
            check_declarable(&declared.item.name, declared.location)?;
            for element in elements(&declared.item, declared.location, &mut lists)? {
                declare(&mut declared_vars, &element, declared.location)?;
                let index = image_vars_i.len() as u32;
                vars_i.insert(element.clone(), index);
                let (value, flags) = int_value(&declared.item.init);
                image_vars_i.push((name_of(&element), value, flags));
            }
        }

        for declared in &header.vars_s {
            check_declarable(&declared.item.name, declared.location)?;
            for element in elements(&declared.item, declared.location, &mut lists)? {
                declare(&mut declared_vars, &element, declared.location)?;
                let index = image_vars_s.len() as u32;
                vars_s.insert(element.clone(), index);
                let (value, flags) = string_value(&declared.item.init);
                image_vars_s.push((name_of(&element), value.to_owned(), flags));
            }
        }

        Ok(Self {
            muscles,
            sensors_f,
            sensors_i,
            vars_f,
            vars_i,
            vars_s,
            lists,
            image_muscles,
            image_sensors_f,
            image_sensors_i,
            image_vars_f,
            image_vars_i,
            image_vars_s,
        })
    }
}

fn name_of(text: &SmolStr) -> Name {
    Name::new(text).expect("the ident parser only produces identifiers")
}

/// Expand one declaration into its element names.
///
/// A plain declaration is itself; `xs[3]` is `xs_0..xs_2`. `lists` is what lets
/// a later `xs[1]` be checked for range instead of reported as an unknown name.
fn elements<T>(
    declared: &VarDecl<T>,
    location: Location,
    lists: &mut HashMap<SmolStr, u32>,
) -> Result<Vec<SmolStr>, ImageGenError> {
    let Some(len) = declared.len else {
        return Ok(vec![declared.name.clone()]);
    };
    if lists.insert(declared.name.clone(), len).is_some() {
        return Err(ImageGenError::DuplicateName {
            name: declared.name.clone(),
            location,
        });
    }
    Ok((0..len)
        .map(|index| SmolStr::new(format!("{}_{index}", declared.name)))
        .collect())
}

fn declare(
    declared: &mut HashMap<SmolStr, Location>,
    name: &SmolStr,
    location: Location,
) -> Result<(), ImageGenError> {
    if declared.insert(name.clone(), location).is_some() {
        return Err(ImageGenError::DuplicateName {
            name: name.clone(),
            location,
        });
    }
    Ok(())
}

fn float_value(init: &VarInit<f32>) -> (f32, VarFlags) {
    match init {
        VarInit::Value(value) => (*value, VarFlags::NONE),
        VarInit::RequiredInput => (0.0, VarFlags::INPUT),
        VarInit::DefaultedInput(value) => (*value, VarFlags::defaulted_input()),
    }
}

fn int_value(init: &VarInit<i32>) -> (i32, VarFlags) {
    match init {
        VarInit::Value(value) => (*value, VarFlags::NONE),
        VarInit::RequiredInput => (0, VarFlags::INPUT),
        VarInit::DefaultedInput(value) => (*value, VarFlags::defaulted_input()),
    }
}

fn string_value(init: &VarInit<SmolStr>) -> (&str, VarFlags) {
    match init {
        VarInit::Value(value) => (value.as_str(), VarFlags::NONE),
        VarInit::RequiredInput => ("", VarFlags::INPUT),
        VarInit::DefaultedInput(value) => (value.as_str(), VarFlags::defaulted_input()),
    }
}

/// The two built-in sensor names, which are known to be identifiers.
fn builtin(text: &'static str) -> Name {
    Name::new(text).expect("the built-in names are identifiers")
}

fn check_declarable(name: &SmolStr, location: Location) -> Result<(), ImageGenError> {
    if is_reserved_name(name) {
        Err(ImageGenError::ReservedName {
            name: name.clone(),
            location,
        })
    } else {
        Ok(())
    }
}

/// One source instruction together with where it starts in the code.
struct Emission<'a> {
    insn: &'a AsmInsn,
    location: Location,
    start_pc: usize,
}

/// First pass (`docs/asm.md` §5): labels point at the instruction that follows
/// them. Every source instruction is exactly one emitted instruction now that
/// `.group` is gone.
struct Layout<'a> {
    labels: BTreeMap<SmolStr, (usize, Location)>,
    emissions: Vec<Emission<'a>>,
    /// Instruction count before the implicit `HALT`.
    code_len: usize,
}

fn layout<'a>(items: &'a [Located<TextItem>]) -> Result<Layout<'a>, ImageGenError> {
    let mut labels = BTreeMap::new();
    let mut emissions = Vec::new();
    let mut pc = 0usize;

    for located in items {
        let location = located.location;
        match &located.item {
            TextItem::Label(name) => {
                if labels.insert(name.clone(), (pc, location)).is_some() {
                    return Err(ImageGenError::DuplicateLabel {
                        label: name.clone(),
                        location,
                    });
                }
            }
            TextItem::Insn(insn) => {
                emissions.push(Emission {
                    insn,
                    location,
                    start_pc: pc,
                });
                pc += 1;
            }
        }
    }

    Ok(Layout {
        labels,
        emissions,
        code_len: pc,
    })
}

/// Second pass: one `Insn` per emission.
///
/// `start_pc` is fixed by the layout pass, so this needs no mutable code buffer
/// and no running counter: `pc`, and therefore the jump offset, is known before
/// the first item is yielded.
fn emit<'a, 'i>(
    layout: &'a Layout<'i>,
    symbols: &'a Symbols,
    reasons: &'a ReasonTable,
) -> impl Iterator<Item = Result<(Insn, Location), ImageGenError>> + 'a {
    layout.emissions.iter().map(move |emission| {
        emit_insn(
            emission.insn,
            emission.location,
            emission.start_pc,
            &layout.labels,
            symbols,
            reasons,
        )
        .map(|insn| (insn, emission.location))
    })
}

fn emit_insn(
    asm: &AsmInsn,
    location: Location,
    pc: usize,
    labels: &BTreeMap<SmolStr, (usize, Location)>,
    symbols: &Symbols,
    reasons: &ReasonTable,
) -> Result<Insn, ImageGenError> {
    let mut insn = Insn::new(asm.op);

    for operand in &asm.operands {
        match operand {
            AsmOperand::Reg { id, name, .. } => match *name {
                RegName::Rd => insn.rd = *id,
                RegName::Ra => insn.ra = *id,
                RegName::Rb => insn.rb = *id,
                RegName::Rc => insn.rc = *id,
            },
            AsmOperand::ImmF32(value) => insn.imm = (*value).to_bits(),
            AsmOperand::ImmI32(value) => insn.imm = *value as u32,
            AsmOperand::ImmNone => {}
            AsmOperand::Index(name) => {
                insn.imm = match asm.op {
                    OpCode::Fexcite | OpCode::Iexcite | OpCode::Sexcite => {
                        resolve_muscle(asm.op, name, location, symbols)?
                    }
                    _ => resolve_index(asm.op, name, location, symbols)?,
                };
            }
            // The string operand is the second half of `SEXCITE`'s packed
            // immediate; the muscle half is already in `insn.imm`.
            AsmOperand::StrVar(name) => {
                let var = resolve_string_var(name, location, symbols)?;
                let muscle = u16::try_from(insn.imm)
                    .expect("the muscle count is capped below 2^16 by the caller");
                insn.imm = string_excite(muscle, var);
            }
            AsmOperand::Target(name) => {
                let (target, _) =
                    *labels
                        .get(name)
                        .ok_or_else(|| ImageGenError::UndefinedLabel {
                            label: name.clone(),
                            location,
                        })?;
                let offset = jump_offset(pc, target)
                    .ok_or(ImageGenError::JumpOffsetOverflow { pc, location })?;
                insn.imm = offset as u32;
            }
            AsmOperand::Text(_) => insn.imm = reasons.index(location),
        }
    }

    Ok(insn)
}

fn expected_muscle(op: OpCode) -> MuscleType {
    match op {
        OpCode::Fexcite => MuscleType::F32,
        OpCode::Iexcite => MuscleType::I32,
        OpCode::Sexcite => MuscleType::String,
        _ => unreachable!("only the three excite opcodes reach this"),
    }
}

fn resolve_muscle(
    op: OpCode,
    name: &SmolStr,
    location: Location,
    symbols: &Symbols,
) -> Result<u32, ImageGenError> {
    let expanded = expand_ref(name, location, symbols)?;
    let muscle =
        symbols
            .muscles
            .get(&expanded)
            .ok_or_else(|| ImageGenError::UnknownExciteTarget {
                name: expanded.clone(),
                location,
            })?;
    let expected = expected_muscle(op);
    if muscle.ty != expected {
        return Err(ImageGenError::MuscleTypeMismatch {
            op,
            name: expanded,
            expected,
            found: muscle.ty,
            location,
        });
    }
    Ok(muscle.index)
}

fn resolve_string_var(
    name: &SmolStr,
    location: Location,
    symbols: &Symbols,
) -> Result<u16, ImageGenError> {
    let expanded = expand_ref(name, location, symbols)?;
    let index =
        symbols
            .vars_s
            .get(&expanded)
            .copied()
            .ok_or_else(|| ImageGenError::UnknownStringVar {
                name: expanded.clone(),
                location,
            })?;
    Ok(u16::try_from(index).expect("the string-variable count is capped below 2^16"))
}

fn resolve_index(
    op: OpCode,
    name: &SmolStr,
    location: Location,
    symbols: &Symbols,
) -> Result<u32, ImageGenError> {
    let expanded = expand_ref(name, location, symbols)?;
    let (table, unknown) = match op {
        OpCode::Fsense => (
            &symbols.sensors_f,
            ImageGenError::UnknownSensorF {
                name: expanded.clone(),
                location,
            },
        ),
        OpCode::Isense => (
            &symbols.sensors_i,
            ImageGenError::UnknownSensorI {
                name: expanded.clone(),
                location,
            },
        ),
        OpCode::Fvget | OpCode::Fvset => (
            &symbols.vars_f,
            ImageGenError::UnknownVarF {
                name: expanded.clone(),
                location,
            },
        ),
        OpCode::Ivget | OpCode::Ivset => (
            &symbols.vars_i,
            ImageGenError::UnknownVarI {
                name: expanded.clone(),
                location,
            },
        ),
        // No other opcode declares an `Index` operand. Treat the impossible
        // combination as a malformed instruction rather than a panic.
        _ => {
            return Err(ImageGenError::MissingIndexOperand { op, location });
        }
    };

    table.get(&expanded).copied().ok_or(unknown)
}

/// Turn a source reference into the flat name it addresses.
///
/// `xs[2]` is `xs_2`. A source-declared list also carries its length, so an
/// out-of-range index is a precise error; a rig sensor list is expanded in the
/// manifest, so a bad index falls through to "unknown name".
fn expand_ref(
    name: &SmolStr,
    location: Location,
    symbols: &Symbols,
) -> Result<SmolStr, ImageGenError> {
    let Some((base, index)) = split_ref(name) else {
        if symbols.lists.contains_key(name) {
            return Err(ImageGenError::ListIndexRequired {
                name: name.clone(),
                location,
            });
        }
        return Ok(name.clone());
    };
    if let Some(&len) = symbols.lists.get(base)
        && index >= len
    {
        return Err(ImageGenError::ListIndexOutOfRange {
            name: SmolStr::new(base),
            index,
            len,
            location,
        });
    }
    Ok(SmolStr::new(format!("{base}_{index}")))
}

fn split_ref(text: &str) -> Option<(&str, u32)> {
    let open = text.find('[')?;
    let inner = text.get(open + 1..text.len().checked_sub(1)?)?;
    if inner.is_empty() || !inner.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let base = &text[..open];
    if base.is_empty() {
        return None;
    }
    Some((base, inner.parse().ok()?))
}

/// Append the implicit `HALT` (§5) when the source does not end in one.
/// Returns whether it had to, so the caller can keep the location vector in
/// step with the code.
fn append_trailing_halt(code: &mut Vec<Insn>) -> bool {
    if code.last().map(|insn| insn.op) == Some(OpCode::Halt) {
        return false;
    }
    code.push(Insn::new(OpCode::Halt));
    true
}

fn check_labels(
    labels: &BTreeMap<SmolStr, (usize, Location)>,
    code_len: usize,
) -> Result<(), ImageGenError> {
    for (label, &(index, location)) in labels {
        if index >= code_len {
            return Err(ImageGenError::LabelOutOfRange {
                label: label.clone(),
                index,
                code_len,
                location,
            });
        }
    }
    Ok(())
}

/// `docs/binfmt.md` §9.3 I6: `target = pc + 1 + off` must stay in `[0, code_len)`.
/// The arithmetic comes from `jump_target`, the single shared function.
fn check_jumps(code: &[Insn], locations: &[Location]) -> Result<(), ImageGenError> {
    for (pc, insn) in code.iter().enumerate() {
        if insn.op.imm_type() != ImmType::JumpOffset {
            continue;
        }
        let offset = insn.imm as i32;
        match jump_target(pc, offset) {
            Some(target) if target < code.len() => {}
            _ => {
                return Err(ImageGenError::JumpTargetOutOfRange {
                    pc,
                    offset,
                    code_len: code.len(),
                    location: locations[pc],
                });
            }
        }
    }
    Ok(())
}

/// `docs/isa.md` §4.8 / §10.7: `WAIT` is a non-negative finite duration no
/// greater than the header's `max_wait`.
fn check_waits(
    code: &[Insn],
    locations: &[Location],
    max_wait: Seconds,
) -> Result<(), ImageGenError> {
    for (pc, insn) in code.iter().enumerate() {
        if insn.op != OpCode::Wait {
            continue;
        }
        let seconds = f32::from_bits(insn.imm);
        match Seconds::new(seconds) {
            Some(seconds) if seconds <= max_wait => {}
            _ => {
                return Err(ImageGenError::InvalidWait {
                    pc,
                    seconds,
                    location: locations[pc],
                });
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingState {
    Unreached,
    Clear,
    Set(usize),
}

/// `docs/asm.md` §6 第 6 条: a boolean dataflow over the CFG. `FEXCITE` sets pending,
/// `FLUSH` clears it, and a suspend point or `HALT` may only be reached clean.
/// Branches join with **union** (pending on any incoming edge is pending), which
/// is why a linear scan is not enough.
fn check_pending(code: &[Insn], locations: &[Location]) -> Result<(), ImageGenError> {
    let len = code.len();
    if len == 0 {
        return Ok(());
    }

    let mut states = vec![PendingState::Unreached; len];
    let mut queue = VecDeque::new();
    states[0] = PendingState::Clear;
    queue.push_back(0usize);

    while let Some(pc) = queue.pop_front() {
        let state = states[pc];
        let insn = code[pc];

        if matches!(
            insn.op,
            OpCode::Yield | OpCode::Wait | OpCode::Intr | OpCode::Halt
        ) && let PendingState::Set(excite_pc) = state
        {
            return Err(ImageGenError::PendingNotFlushed {
                excite_pc,
                suspend_pc: pc,
                location: locations[pc],
            });
        }

        let after = match insn.op {
            OpCode::Fexcite | OpCode::Iexcite | OpCode::Sexcite => PendingState::Set(pc),
            OpCode::Flush => PendingState::Clear,
            _ => state,
        };

        let mut successors = [None, None];
        match insn.op {
            OpCode::Halt => {}
            OpCode::Jmp => successors[0] = jump_target(pc, insn.imm as i32),
            OpCode::Yield | OpCode::Wait => successors[0] = Some(pc + 1),
            op if op.imm_type() == ImmType::JumpOffset => {
                successors[0] = Some(pc + 1);
                successors[1] = jump_target(pc, insn.imm as i32);
            }
            _ => successors[0] = Some(pc + 1),
        }

        for successor in successors.into_iter().flatten() {
            if successor >= len {
                continue;
            }
            let merged = merge_pending(states[successor], after);
            if merged != states[successor] {
                states[successor] = merged;
                queue.push_back(successor);
            }
        }
    }

    Ok(())
}

fn merge_pending(old: PendingState, new: PendingState) -> PendingState {
    match (old, new) {
        (PendingState::Unreached, other) | (other, PendingState::Unreached) => other,
        (PendingState::Clear, PendingState::Clear) => PendingState::Clear,
        (PendingState::Set(a), PendingState::Set(b)) => PendingState::Set(a.min(b)),
        (PendingState::Set(a), PendingState::Clear)
        | (PendingState::Clear, PendingState::Set(a)) => PendingState::Set(a),
    }
}
