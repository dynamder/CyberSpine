//! Loader tests: the positive round trips, and one negative case per checklist
//! line in `docs/binfmt.md` §9.
//!
//! **Why one test per rule.** "It was rejected" is not the property being
//! claimed. The claim is that *this* rule rejected it, so every negative test
//! asserts a specific error variant. Anything weaker would pass just as well
//! against a loader that rejected everything.
//!
//! **Why `forge`.** §8 makes the canonical writer the only source of a valid
//! file, so a file that violates the layout has no producer — no `Image` can
//! express it. The negative tests therefore patch the bytes and *repair the
//! hash*, exactly as a forger would. Without the repair every one of them would
//! be measuring C6 instead of its own rule.

use cyberspine_core::binfmt::image::{
    HASH_LEN, HEADER_LEN, INSN_LEN, Image, MAX_IMAGE_LEN, SensorSource,
};
use cyberspine_core::binfmt::load::VerifiedImage;
use cyberspine_core::binfmt::load::{LoadError, Table};
use cyberspine_core::binfmt::{Diagnostics, Level};
use cyberspine_core::isa::register::RegId;
use cyberspine_core::isa::{Insn, OpCode};
use cyberspine_core::rig::Name;

fn n(text: &str) -> Name {
    Name::new(text).expect("test fixture name")
}

fn raw_name(text: &str) -> Name {
    cyberspine_testkit::raw_name(text)
}

// ---------------------------------------------------------------------------
// Fixed-header offsets (§4), transcribed independently of the writer
// ---------------------------------------------------------------------------

const OFF_MAGIC: usize = 0;
const OFF_FORMAT_VERSION: usize = 4;
const OFF_ISA_VERSION: usize = 6;
const OFF_RESERVED_A: usize = 8;
const OFF_FLAGS: usize = 10;
const OFF_FILE_LEN: usize = 12;
const OFF_CODE_LEN: usize = 16;
const OFF_RESERVED0: usize = 22;
const OFF_MUSCLE_COUNT: usize = 24;
const OFF_SENSOR_F_COUNT: usize = 28;
const OFF_SENSOR_I_COUNT: usize = 32;
const OFF_VAR_F_COUNT: usize = 36;
const OFF_VAR_I_COUNT: usize = 40;
const OFF_HZ: usize = 44;
const OFF_VAR_S_COUNT: usize = 48;
const OFF_FUEL: usize = 52;
const OFF_MAX_WAIT: usize = 56;
const OFF_RIG: usize = 64;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn image_with(ops: &[Insn]) -> Image {
    Image::new(ops.to_vec())
}

/// An instruction with only the fields the caller names; the rest are zero.
/// `encode` writes only the fields the opcode declares, so zeroed extra fields
/// are harmless.
fn insn(op: OpCode, rd: u8, ra: u8, imm: u32) -> Insn {
    Insn {
        op,
        rd: RegId::new(rd).expect("rd < 64"),
        ra: RegId::new(ra).expect("ra < 64"),
        rb: RegId::ZERO,
        rc: RegId::ZERO,
        imm,
    }
}

/// Assemble a raw instruction word, re-deriving the layout (`isa.md` §1.1).
fn raw_word(op: u8, rd: u64, ra: u64, rb: u64, rc: u64, imm: u32) -> u64 {
    ((op as u64) << 56) | (rd << 50) | (ra << 44) | (rb << 38) | (rc << 32) | imm as u64
}

/// Patch bytes, then repair the trailing hash.
///
/// Repairing is the point: it leaves the file internally consistent except for
/// the single defect the test introduced, so the rule under test is the one that
/// fires.
fn forge(image: &Image, patches: &[(usize, &[u8])]) -> Vec<u8> {
    let mut bytes = image.to_bytes();
    for (offset, value) in patches {
        bytes[*offset..*offset + value.len()].copy_from_slice(value);
    }
    let end = bytes.len() - HASH_LEN;
    let digest = blake3::hash(&bytes[..end]);
    bytes[end..].copy_from_slice(digest.as_bytes());
    bytes
}

fn reject(bytes: &[u8]) -> LoadError {
    match VerifiedImage::from_bytes(bytes) {
        Ok(image) => panic!(
            "expected rejection, but the loader accepted a {} instruction image",
            image.code().len()
        ),
        Err(err) => err,
    }
}

// ===========================================================================
// Positive: the round trip
// ===========================================================================

#[test]
fn a_minimal_image_round_trips() {
    let image = Image::halt_only();
    let loaded = VerifiedImage::from_bytes(&image.to_bytes()).expect("the minimum legal file");
    assert_eq!(
        loaded.to_bytes(),
        image.to_bytes(),
        "the writer reproduces what the reader read"
    );
}

#[test]
fn a_populated_image_round_trips() {
    let mut image = image_with(&[
        insn(OpCode::Fexcite, 0, 3, 0),
        insn(OpCode::Fsense, 4, 0, 0),
        insn(OpCode::Yield, 0, 0, 0),
        insn(OpCode::Halt, 0, 0, 0),
    ]);
    image.push_muscle(&n("mouth_open"), cyberspine_core::rig::MuscleType::F32);
    image.push_sensor_f(&n("dt"), SensorSource::BuiltinDt);
    image.push_sensor_f(&n("pressure"), SensorSource::Backend);
    image.push_sensor_i(&n("tick"), SensorSource::BuiltinTick);
    image.push_sensor_i(&n("errors"), SensorSource::Backend);
    image.push_var_f(
        &n("gain"),
        0.5,
        cyberspine_core::binfmt::image::VarFlags::NONE,
    );
    image.push_var_i(
        &n("count"),
        -7,
        cyberspine_core::binfmt::image::VarFlags::NONE,
    );
    image.header_mut().layer = 3;
    image.header_mut().fuel = 1234;

    let loaded = VerifiedImage::from_bytes(&image.to_bytes()).expect("a well-formed image");
    assert_eq!(
        loaded.to_bytes(),
        image.to_bytes(),
        "the writer reproduces what the reader read"
    );
}

#[test]
fn float_var_initial_values_round_trip_bit_for_bit() {
    // §6.4: the initial value is stored as a bit pattern, so NaN payloads and
    // both signed zeros have to survive. `f32` equality cannot express that,
    // which is exactly why this compares bits.
    let cases: [u32; 5] = [
        0x0000_0000,
        0x8000_0000,
        0x7FC0_0001,
        0xFFC0_0001,
        0x0000_0001,
    ];

    let mut image = Image::halt_only();
    for (i, bits) in cases.iter().enumerate() {
        image.push_var_f(
            &n(&format!("v{i}")),
            f32::from_bits(*bits),
            cyberspine_core::binfmt::image::VarFlags::NONE,
        );
    }

    let loaded = VerifiedImage::from_bytes(&image.to_bytes()).expect("a well-formed image");
    let bits: Vec<u32> = loaded.vars_f().iter().map(|v| v.init.to_bits()).collect();
    assert_eq!(bits, cases.to_vec());
}

#[test]
fn the_content_hash_matches_the_bytes_it_came_from() {
    let image = Image::halt_only();
    let bytes = image.to_bytes();
    assert_eq!(
        Image::content_hash(&bytes).expect("a written image carries a hash"),
        blake3::hash(&bytes[..bytes.len() - HASH_LEN])
    );
    assert!(matches!(
        Image::content_hash(&bytes[..HASH_LEN - 1]),
        Err(LoadError::TooShort { .. })
    ));
}

// ===========================================================================
// §9.1 container
// ===========================================================================

#[test]
fn c1_a_file_shorter_than_the_minimum_is_refused() {
    assert!(matches!(
        reject(&[0u8; 100]),
        LoadError::TooShort { len: 100 }
    ));
    assert!(matches!(reject(&[]), LoadError::TooShort { len: 0 }));
}

#[test]
fn c1_a_bad_magic_is_refused() {
    let image = Image::halt_only();
    let bytes = forge(&image, &[(OFF_MAGIC, b"XSPC")]);
    assert!(matches!(reject(&bytes), LoadError::BadMagic { found } if &found == b"XSPC"));
}

#[test]
fn c1_a_declared_length_that_disagrees_with_the_file_is_refused() {
    let image = Image::halt_only();
    let bytes = forge(&image, &[(OFF_FILE_LEN, &(136u32 + 1).to_le_bytes())]);
    assert!(matches!(
        reject(&bytes),
        LoadError::FileLenMismatch {
            declared: 137,
            actual: 136
        }
    ));
}

#[test]
fn c2_a_different_major_is_refused() {
    let image = Image::halt_only();

    // A different major is a different layout, so it must not be guessed at.
    for major in [1u16, 3] {
        let wrong_major = forge(
            &image,
            &[(OFF_FORMAT_VERSION, &(major << 11).to_le_bytes())],
        );
        assert!(matches!(
            reject(&wrong_major),
            LoadError::UnsupportedFormatVersion { declared } if declared == major << 11
        ));
    }
}

#[test]
fn c2_a_newer_minor_is_reported_but_not_refused() {
    let image = Image::halt_only();

    // §10 promises a minor change does not alter parsing, so the loader notes the
    // mismatch and lets the ordinary rules decide. An image that really did change
    // how the bytes are read fails on its own rule (C7, C3) further down.
    let mut diagnostics = Diagnostics::default();
    let bytes = forge(
        &image,
        &[(
            OFF_FORMAT_VERSION,
            &((2u16 << 11) | (7u16 << 6)).to_le_bytes(),
        )],
    );
    let loaded = VerifiedImage::from_bytes_with(&bytes, &mut diagnostics)
        .expect("a newer minor is readable");
    assert_eq!(loaded.header().format_version & 0x7ff, 7 << 6);

    assert_eq!(diagnostics.items().len(), 1);
    let warning = &diagnostics.items()[0];
    assert_eq!(warning.level, Level::Warning);
    assert_eq!(warning.code.as_str(), "binfmt.C2");
}

#[test]
fn c2_a_patch_bump_is_not_even_a_diagnostic() {
    let image = Image::halt_only();

    // A patch is the same format; there is nothing to report.
    let mut diagnostics = Diagnostics::default();
    let bytes = forge(
        &image,
        &[(OFF_FORMAT_VERSION, &((2u16 << 11) | 9).to_le_bytes())],
    );
    VerifiedImage::from_bytes_with(&bytes, &mut diagnostics).expect("a patch bump is readable");
    assert!(
        diagnostics.items().is_empty(),
        "a patch bump says nothing: {:?}",
        diagnostics.items()
    );
}

#[test]
fn c2_isa_version_is_accepted_only_in_the_supported_set() {
    let image = Image::halt_only();

    // 2 is the current version: typed muscles and string excite stepped it.
    let current = forge(&image, &[(OFF_ISA_VERSION, &2u16.to_le_bytes())]);
    assert!(
        VerifiedImage::from_bytes(&current).is_ok(),
        "isa_version = 2 is the current version and must be accepted"
    );

    let newer = forge(&image, &[(OFF_ISA_VERSION, &3u16.to_le_bytes())]);
    assert!(matches!(
        reject(&newer),
        LoadError::UnsupportedIsaVersion { found: 3 }
    ));
}

#[test]
fn c3_every_reserved_field_must_be_zero() {
    // "Undefined bits are refused, not ignored" — each still-reserved region is
    // checked. Offset 48 is `var_s_count` in v2 (it was the retired
    // `reserved_b`), offset 60 is `reason_count`, and the last 32 header bytes
    // are the rig fingerprint.
    let image = Image::halt_only();

    for (offset, field, width, bit) in [
        (OFF_RESERVED_A, "reserved_a", 2usize, 1u8),
        // Bit 0 of `flags` is defined (`HAS_DEBUG`, `binfmt.md` §6.7); the first
        // still-undefined bit is where "unknown bits are refused" is measured.
        (OFF_FLAGS, "flags", 2, 0b10),
        (OFF_RESERVED0, "reserved0", 2, 1),
    ] {
        let mut patch = vec![0u8; width];
        patch[0] = bit;
        let bytes = forge(&image, &[(offset, &patch)]);
        match reject(&bytes) {
            LoadError::ReservedNotZero { field: found } => {
                assert_eq!(found, field, "the wrong reserved field was reported")
            }
            other => panic!("{field} = 1 was not refused: {other}"),
        }
    }
}

#[test]
fn a_rig_fingerprint_survives_the_round_trip() {
    let rig = cyberspine_core::rig::Rig::new("test-rig", 1)
        .muscle_f(n("mouth"))
        .sensor_f(n("blink"))
        .sensor_i(n("gaze"));
    let fingerprint = rig.fingerprint();

    let mut image = Image::halt_only();
    image.header_mut().rig = fingerprint;
    let bytes = image.to_bytes();

    assert_eq!(
        &bytes[OFF_RIG..OFF_RIG + 32],
        &fingerprint.0,
        "the fingerprint lives in the header's last 32 bytes"
    );

    let loaded = VerifiedImage::from_bytes(&bytes).expect("a fingerprinted image loads");
    assert_eq!(loaded.header().rig, fingerprint);
    assert!(!loaded.header().rig.is_unbound());
}

#[test]
fn c4_hz_must_be_positive() {
    let image = Image::halt_only();
    let bytes = forge(&image, &[(OFF_HZ, &0u32.to_le_bytes())]);
    assert!(matches!(reject(&bytes), LoadError::ZeroHz));
}

#[test]
fn c4_max_wait_must_be_non_negative_and_finite() {
    let image = Image::halt_only();

    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0] {
        let bytes = forge(&image, &[(OFF_MAX_WAIT, &bad.to_bits().to_le_bytes())]);
        assert!(
            matches!(reject(&bytes), LoadError::InvalidMaxWait { .. }),
            "max_wait = {bad} was accepted"
        );
    }
}

#[test]
fn c5_a_count_that_cannot_fit_the_file_is_refused_before_allocating() {
    // The allocation bomb: a 136-byte file claiming four billion instructions.
    // 8 x 4e9 is 32 GB, so this must be caught by arithmetic on the declared
    // counts, before any `Vec::with_capacity`.
    let image = Image::halt_only();
    let bytes = forge(&image, &[(OFF_CODE_LEN, &u32::MAX.to_le_bytes())]);

    match reject(&bytes) {
        LoadError::CountsExceedFileLen {
            lower_bound,
            file_len,
        } => {
            assert_eq!(lower_bound, 96 + 8 * u32::MAX as u64 + 32);
            assert_eq!(file_len, 136);
        }
        other => panic!("a 32 GB declared code section was not refused by C5: {other}"),
    }
}

#[test]
fn c5_is_computed_in_u64_so_the_bound_does_not_wrap() {
    // Every count at its maximum: the sum overflows u32 several times over. If
    // the lower bound were computed in u32 this file would look affordable.
    let image = Image::halt_only();
    let max = u32::MAX.to_le_bytes();
    let bytes = forge(
        &image,
        &[
            (OFF_CODE_LEN, &max),
            (OFF_MUSCLE_COUNT, &max),
            (OFF_SENSOR_F_COUNT, &max),
            (OFF_SENSOR_I_COUNT, &max),
            (OFF_VAR_F_COUNT, &max),
            (OFF_VAR_I_COUNT, &max),
            (OFF_VAR_S_COUNT, &max),
        ],
    );

    match reject(&bytes) {
        LoadError::CountsExceedFileLen { lower_bound, .. } => {
            let per_table = 3 + 3 + 3 + 7 + 7 + 4;
            assert_eq!(
                lower_bound,
                96 + 8 * u32::MAX as u64 + 32 + per_table * u32::MAX as u64,
                "every table contributes its own row width, not a shared minimum"
            );
        }
        other => panic!("the wrapped bound was accepted: {other}"),
    }
}

#[test]
fn c6_a_corrupt_file_is_refused_by_the_hash() {
    // Flip one bit and leave the hash alone: corruption, not forgery.
    let image = Image::halt_only();
    let mut bytes = image.to_bytes();
    bytes[OFF_FUEL] ^= 0x01;

    assert!(matches!(
        reject(&bytes),
        LoadError::ContentHashMismatch { .. }
    ));
}

#[test]
fn c7_bytes_between_the_tables_and_the_hash_are_refused() {
    // Two instructions declared as one: the second word is neither code nor
    // table, and the file must not be accepted with it sitting there unread.
    let image = image_with(&[insn(OpCode::Nop, 0, 0, 0), insn(OpCode::Halt, 0, 0, 0)]);
    let bytes = forge(&image, &[(OFF_CODE_LEN, &1u32.to_le_bytes())]);

    assert!(matches!(
        reject(&bytes),
        LoadError::TrailingBytes {
            consumed: 104,
            expected: 112
        }
    ));
}

#[test]
fn c8_code_len_zero_is_refused() {
    let image = Image::halt_only();
    let bytes = forge(&image, &[(OFF_CODE_LEN, &0u32.to_le_bytes())]);
    assert!(matches!(reject(&bytes), LoadError::CodeLenZero));
}

#[test]
fn c8_the_last_instruction_must_be_halt() {
    // Also I8, which is the same rule stated at instruction level.
    let image = image_with(&[insn(OpCode::Nop, 0, 0, 0)]);
    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::MissingTrailingHalt
    ));

    let image = image_with(&[insn(OpCode::Yield, 0, 0, 0)]);
    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::MissingTrailingHalt
    ));
}

// ===========================================================================
// §9.2 metadata
// ===========================================================================

#[test]
fn m1_an_empty_name_is_refused() {
    // Note the file has to carry slack for C5 to pass first. Its lower bound
    // assumes every metadata entry is at least 2 bytes, which is exactly right
    // for a *valid* file (§6.1 makes empty names illegal) but one byte too many
    // for an empty one. A longer valid name supplies that slack; without it C5
    // fires and this test would be measuring the wrong rule.
    let mut image = Image::halt_only();
    image.push_muscle(
        &n("a_reasonably_long_name"),
        cyberspine_core::rig::MuscleType::F32,
    );
    image.push_muscle(&raw_name(""), cyberspine_core::rig::MuscleType::F32);

    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::EmptyName {
            table: Table::Muscles,
            index: 1
        }
    ));
}

#[test]
fn m1_a_name_that_is_not_an_ascii_identifier_is_refused() {
    // §6.1's v1 narrowing. Binding compares names byte for byte, so anything
    // that can look identical while differing is a hazard worth excluding.
    for bad in ["9lives", "with-dash", "with space", "café", "a.b"] {
        let mut image = Image::halt_only();
        image.push_muscle_only(&raw_name(bad), cyberspine_core::rig::MuscleType::F32);
        match reject(&image.to_bytes()) {
            LoadError::NameNotAnIdentifier { name, .. } => assert_eq!(name, bad),
            other => panic!("{bad:?} was not refused as a non-identifier: {other}"),
        }
    }

    // The legal edge of the same rule: `_` is a valid identifier on its own, and
    // digits are fine after the first character.
    let mut image = Image::halt_only();
    image.push_muscle(&n("_"), cyberspine_core::rig::MuscleType::F32);
    image.push_muscle(&n("_9x"), cyberspine_core::rig::MuscleType::F32);
    assert!(
        VerifiedImage::from_bytes(&image.to_bytes()).is_ok(),
        "'_' and '_9x' are valid identifiers"
    );
}

#[test]
fn m2_a_repeated_name_within_one_table_is_refused() {
    // Ambiguity at bind time: two muscles called "jaw" cannot be told apart.
    let mut image = Image::halt_only();
    image.push_muscle(&n("jaw"), cyberspine_core::rig::MuscleType::F32);
    image.push_muscle(&n("jaw"), cyberspine_core::rig::MuscleType::F32);

    match reject(&image.to_bytes()) {
        LoadError::DuplicateName {
            table,
            index: 1,
            name,
        } => {
            assert_eq!(table, Table::Muscles);
            assert_eq!(name, "jaw");
        }
        other => panic!("a duplicate muscle name was not refused: {other}"),
    }
}

/// M2 is O(n log n): C5 bounds a table by the file length, so a legal 4 MiB
/// image can declare tens of thousands of rows. The scan this replaced compared
/// each row against every earlier one, which took minutes on a file this size.
#[test]
fn m2_is_linear_enough_for_a_large_table() {
    let mut image = Image::halt_only();
    for index in 0..40_000 {
        image.push_var_f(
            &n(&format!("v{index}")),
            0.0,
            cyberspine_core::binfmt::image::VarFlags::NONE,
        );
    }
    let bytes = image.to_bytes();

    let started = std::time::Instant::now();
    VerifiedImage::from_bytes(&bytes).expect("the image is legal");
    let elapsed = started.elapsed();

    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "loading 40k variables took {elapsed:?}"
    );
}

#[test]
fn m2_names_are_only_unique_within_a_table() {
    // Variables are their own namespace, so a variable may share a name with a
    // muscle or a sensor. The three *var* tables, however, are one namespace:
    // the host addresses an input by name.
    let mut image = Image::halt_only();
    image.push_muscle(&n("shared"), cyberspine_core::rig::MuscleType::F32);
    image.push_sensor_i(&n("shared"), SensorSource::Backend);
    image.push_var_f(
        &n("shared"),
        0.0,
        cyberspine_core::binfmt::image::VarFlags::NONE,
    );
    assert!(VerifiedImage::from_bytes(&image.to_bytes()).is_ok());

    let mut duplicate = Image::halt_only();
    duplicate.push_var_f(
        &n("shared"),
        0.0,
        cyberspine_core::binfmt::image::VarFlags::NONE,
    );
    duplicate.push_var_i(
        &n("shared"),
        0,
        cyberspine_core::binfmt::image::VarFlags::NONE,
    );
    assert!(matches!(
        reject(&duplicate.to_bytes()),
        LoadError::DuplicateName {
            table: Table::VarsI,
            ..
        }
    ));
}

#[test]
fn m3_sensor_f_count_must_cover_every_muscle() {
    // One muscle, no read-back sensor: the invariant in §6.2 has nothing to
    // point at.
    let mut image = Image::halt_only();
    image.push_muscle_only(&n("jaw"), cyberspine_core::rig::MuscleType::F32);

    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::SensorFCountBelowReadbacks {
            readbacks: 1,
            sensor_f_count: 0
        }
    ));
}

#[test]
fn m4_a_readback_sensor_must_carry_the_same_name() {
    let mut image = Image::halt_only();
    image.push_muscle_only(&n("jaw"), cyberspine_core::rig::MuscleType::F32);
    image.push_sensor_f(&n("jaw_"), SensorSource::Muscle);

    match reject(&image.to_bytes()) {
        LoadError::ReadbackNameMismatch {
            table: Table::SensorsF,
            index: 0,
            muscle,
            sensor,
        } => {
            assert_eq!(muscle, "jaw");
            assert_eq!(sensor, "jaw_");
        }
        other => panic!("a misnamed read-back sensor was not refused: {other}"),
    }
}

#[test]
fn m4_a_readback_sensor_must_be_sourced_from_the_muscle() {
    // Same name, wrong channel: FSENSE and FEXCITE would then disagree about
    // which integer means "jaw".
    let mut image = Image::halt_only();
    image.push_muscle_only(&n("jaw"), cyberspine_core::rig::MuscleType::F32);
    image.push_sensor_f(&n("jaw"), SensorSource::Backend);

    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::ReadbackSourceMismatch {
            table: Table::SensorsF,
            index: 0,
            found: SensorSource::Backend
        }
    ));
}

#[test]
fn m5_an_undefined_source_byte_is_refused() {
    let mut image = Image::halt_only();
    image.push_muscle(&n("a"), cyberspine_core::rig::MuscleType::F32);
    let mut bytes = image.to_bytes();
    // sensors_f[0]'s src byte: after the header, the code, and both names.
    let src = HEADER_LEN + INSN_LEN + 3 + 2;
    bytes[src] = 9;
    let end = bytes.len() - HASH_LEN;
    let digest = blake3::hash(&bytes[..end]);
    bytes[end..].copy_from_slice(digest.as_bytes());

    assert!(matches!(
        reject(&bytes),
        LoadError::UnknownSensorSource {
            table: Table::SensorsF,
            index: 0,
            src: 9
        }
    ));
}

#[test]
fn m5_builtin_dt_and_tick_are_single_and_table_specific() {
    // BUILTIN_TICK in sensors_f: the integer tick cannot be read as a float.
    let mut image = Image::halt_only();
    image.push_sensor_f(&n("t"), SensorSource::BuiltinTick);
    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::SensorSourceNotAllowedHere {
            table: Table::SensorsF,
            index: 0,
            ..
        }
    ));

    // BUILTIN_DT in sensors_i: the same rule the other way.
    let mut image = Image::halt_only();
    image.push_sensor_i(&n("d"), SensorSource::BuiltinDt);
    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::SensorSourceNotAllowedHere {
            table: Table::SensorsI,
            index: 0,
            ..
        }
    ));

    // A second dt.
    let mut image = Image::halt_only();
    image.push_sensor_f(&n("d1"), SensorSource::BuiltinDt);
    image.push_sensor_f(&n("d2"), SensorSource::BuiltinDt);
    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::DuplicateBuiltinDt { index: 1 }
    ));

    // A second tick.
    let mut image = Image::halt_only();
    image.push_sensor_i(&n("t1"), SensorSource::BuiltinTick);
    image.push_sensor_i(&n("t2"), SensorSource::BuiltinTick);
    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::DuplicateBuiltinTick { index: 1 }
    ));
}

#[test]
fn m6_muscle_readback_is_only_legal_where_a_muscle_exists() {
    // One muscle but two MUSCLE sensors: the second has no muscle to read.
    let mut image = Image::halt_only();
    image.push_muscle(&n("a"), cyberspine_core::rig::MuscleType::F32);
    image.push_sensor_f(&n("b"), SensorSource::Muscle);

    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::MuscleSourceNotAllowedHere {
            table: Table::SensorsF,
            index: 1
        }
    ));
}

// ===========================================================================
// The plan M3–M6 imply
// ===========================================================================

#[test]
fn the_plan_resolves_every_sensor_to_its_source() {
    use cyberspine_core::binfmt::plan::{SensorFSource, SensorISource};

    // muscles: [a, b]; sensors_f: readback a, readback b, backend x, dt;
    // sensors_i: backend n, tick. `push_muscle` appends the read-back itself.
    let mut image = Image::halt_only();
    image.push_muscle(&n("a"), cyberspine_core::rig::MuscleType::F32);
    image.push_muscle(&n("b"), cyberspine_core::rig::MuscleType::F32);
    image.push_sensor_f(&n("x"), SensorSource::Backend);
    image.push_sensor_f(&n("dt"), SensorSource::BuiltinDt);
    image.push_sensor_i(&n("n"), SensorSource::Backend);
    image.push_sensor_i(&n("tick"), SensorSource::BuiltinTick);

    let verified = VerifiedImage::from_bytes(&image.to_bytes()).expect("a full image loads");
    let plan = verified.plan();

    assert_eq!(
        plan.f,
        vec![
            SensorFSource::Muscle(0),
            SensorFSource::Muscle(1),
            // The counter is per kind: this is the first backend observable, not
            // sensor #2.
            SensorFSource::Backend(0),
            SensorFSource::Dt,
        ]
    );
    assert_eq!(plan.i, vec![SensorISource::Backend(0), SensorISource::Tick]);
    assert_eq!(plan.backend_counts(), (1, 1));
}

#[test]
fn a_builtin_free_image_has_a_plan_of_the_same_length_as_its_tables() {
    let image = image_with(&[insn(OpCode::Halt, 0, 0, 0)]);
    let verified = VerifiedImage::from_bytes(&image.to_bytes()).expect("a bare image loads");
    let plan = verified.plan();
    assert_eq!(plan.f.len(), verified.sensors_f().len());
    assert_eq!(plan.i.len(), verified.sensors_i().len());
    assert_eq!(plan.backend_counts(), (0, 0));
}

// ===========================================================================
// §9.3 instructions
// ===========================================================================

#[test]
fn i1_a_reserved_opcode_is_refused() {
    // No `Image` can produce a reserved opcode (§8 canonical form), so patch one
    // into the code section and repair the hash, exactly as a forger would.
    let image = image_with(&[insn(OpCode::Nop, 0, 0, 0), insn(OpCode::Halt, 0, 0, 0)]);
    let reserved = raw_word(0x04, 0, 0, 0, 0, 0);
    let bytes = forge(&image, &[(HEADER_LEN, &reserved.to_le_bytes())]);
    match reject(&bytes) {
        LoadError::InvalidInstruction { index: 0, source } => {
            assert_eq!(source.to_string(), "Invalid Operation Code 4");
        }
        other => panic!("a reserved opcode was not refused by I1: {other}"),
    }
}

#[test]
fn i2_a_word_with_unused_bits_set_is_refused() {
    // NOP takes no operand, so imm must be zero. This is the equation that makes
    // the on-disk encoding canonical (§8): a hand-patched word is not.
    // The writer is canonical by construction, so a word with dirty bits has no
    // producer: patch it in and repair the hash.
    let image = image_with(&[insn(OpCode::Nop, 0, 0, 0), insn(OpCode::Halt, 0, 0, 0)]);
    let dirty = raw_word(0xA1, 0, 0, 0, 0, 1); // NOP with imm = 1
    let bytes = forge(&image, &[(HEADER_LEN, &dirty.to_le_bytes())]);
    assert!(matches!(
        reject(&bytes),
        LoadError::NonCanonicalInstruction { index: 0, .. }
    ));

    // A register field an instruction does not use is the other half of I2.
    let dirty = raw_word(0xA0, 0, 0, 0, 7, 0); // HALT with rc = 7
    let bytes = forge(&image, &[(HEADER_LEN, &dirty.to_le_bytes())]);
    assert!(matches!(
        reject(&bytes),
        LoadError::NonCanonicalInstruction { index: 0, .. }
    ));
}

#[test]
fn i3_sensor_indices_must_be_in_range() {
    let image = image_with(&[insn(OpCode::Fsense, 0, 0, 0), insn(OpCode::Halt, 0, 0, 0)]);
    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::SensorIndexOutOfRange {
            index: 0,
            table: Table::SensorsF,
            sensor_id: 0,
            count: 0
        }
    ));

    let image = image_with(&[insn(OpCode::Isense, 0, 0, 3), insn(OpCode::Halt, 0, 0, 0)]);
    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::SensorIndexOutOfRange {
            index: 0,
            table: Table::SensorsI,
            sensor_id: 3,
            count: 0
        }
    ));
}

#[test]
fn i4_variable_indices_must_be_in_range() {
    let image = image_with(&[insn(OpCode::Fvget, 0, 0, 0), insn(OpCode::Halt, 0, 0, 0)]);
    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::VarIndexOutOfRange {
            index: 0,
            table: Table::VarsF,
            var_id: 0,
            count: 0
        }
    ));

    let image = image_with(&[insn(OpCode::Ivset, 0, 0, 2), insn(OpCode::Halt, 0, 0, 0)]);
    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::VarIndexOutOfRange {
            index: 0,
            table: Table::VarsI,
            var_id: 2,
            count: 0
        }
    ));
}

#[test]
fn i5_muscle_indices_must_be_in_range() {
    let image = image_with(&[insn(OpCode::Fexcite, 0, 0, 0), insn(OpCode::Halt, 0, 0, 0)]);
    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::MuscleIndexOutOfRange {
            index: 0,
            muscle_id: 0,
            count: 0
        }
    ));
}

#[test]
fn i6_a_jump_past_the_end_is_refused() {
    let image = image_with(&[insn(OpCode::Jmp, 0, 0, 100), insn(OpCode::Halt, 0, 0, 0)]);
    match reject(&image.to_bytes()) {
        LoadError::JumpTargetOutOfRange {
            index: 0,
            offset: 100,
            code_len: 2,
        } => {}
        other => panic!("a jump past the end was not refused by I6: {other}"),
    }
}

#[test]
fn i6_a_jump_before_the_start_is_refused() {
    // pc 0 with off -5 underflows index 0; `jump_target` returns None and I6
    // reports it with the same variant as a forward overshoot.
    let image = image_with(&[
        insn(OpCode::Jmp, 0, 0, (-5i32) as u32),
        insn(OpCode::Halt, 0, 0, 0),
    ]);
    match reject(&image.to_bytes()) {
        LoadError::JumpTargetOutOfRange {
            index: 0,
            offset: -5,
            ..
        } => {}
        other => panic!("a jump before index 0 was not refused by I6: {other}"),
    }
}

#[test]
fn i6_a_jump_to_the_last_instruction_is_legal() {
    // `target < code_len` — "jump to the end" means the trailing HALT, which is
    // reachable. The boundary must be inclusive on the inside.
    let image = image_with(&[insn(OpCode::Jmp, 0, 0, 0), insn(OpCode::Halt, 0, 0, 0)]);
    assert!(VerifiedImage::from_bytes(&image.to_bytes()).is_ok());

    let image = image_with(&[insn(OpCode::Jmp, 0, 0, 1), insn(OpCode::Halt, 0, 0, 0)]);
    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::JumpTargetOutOfRange { .. }
    ));
}

#[test]
fn i7_wait_must_be_a_non_negative_finite_duration() {
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.5] {
        let image = image_with(&[
            insn(OpCode::Wait, 0, 0, bad.to_bits()),
            insn(OpCode::Halt, 0, 0, 0),
        ]);
        assert!(
            matches!(
                reject(&image.to_bytes()),
                LoadError::WaitNotFiniteOrNegative { index: 0, .. }
            ),
            "WAIT {bad} was accepted"
        );
    }

    // -0.0 is zero, not a negative duration, and is legal.
    let image = image_with(&[
        insn(OpCode::Wait, 0, 0, (-0.0f32).to_bits()),
        insn(OpCode::Halt, 0, 0, 0),
    ]);
    assert!(VerifiedImage::from_bytes(&image.to_bytes()).is_ok());
}

#[test]
fn i7_wait_must_not_exceed_the_headers_max_wait() {
    // WAIT is unbounded by fuel (isa.md §6.4), so the header bounds it instead.
    let image = image_with(&[
        insn(OpCode::Wait, 0, 0, 601.0f32.to_bits()),
        insn(OpCode::Halt, 0, 0, 0),
    ]);
    assert!(matches!(
        reject(&image.to_bytes()),
        LoadError::WaitExceedsMaxWait {
            index: 0,
            seconds: 601.0,
            max: 600.0
        }
    ));

    // Exactly the bound is legal.
    let image = image_with(&[
        insn(OpCode::Wait, 0, 0, 600.0f32.to_bits()),
        insn(OpCode::Halt, 0, 0, 0),
    ]);
    assert!(VerifiedImage::from_bytes(&image.to_bytes()).is_ok());
}

// ===========================================================================
// The disk entry point lives in `cyberspine-runtime`; see its `tests/io.rs`.
// ===========================================================================

#[test]
fn an_oversized_image_is_refused_before_it_is_decoded() {
    let bytes = vec![0u8; MAX_IMAGE_LEN + 1];
    assert!(matches!(
        VerifiedImage::from_bytes(&bytes),
        Err(LoadError::TooLarge { .. })
    ));
}
