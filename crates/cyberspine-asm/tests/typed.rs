//! Typed muscles, string values, inputs, and list references, end to end.

use cyberspine_asm::assembler::{ImageGenError, generate_image, parse};
use cyberspine_core::binfmt::image::{VarFlags, VarI, VarS};
use cyberspine_core::binfmt::load::VerifiedImage;
use cyberspine_core::rig::{MuscleType, Rig};
use cyberspine_testkit::name as n;

const HEADER: &str = ".layer 0\n.clock hz = 60\n.fuel 4096\n.max_wait 600.0\n";

fn rig() -> Rig {
    Rig::new("typed", 1)
        .muscle_f(n("blink"))
        .muscle_i(n("use"))
        .muscle_s(n("equip"))
}

fn source(body: &str) -> String {
    format!("{HEADER}{body}")
}

#[test]
fn typed_muscles_bind_to_their_own_opcodes() {
    let src = source(
        "\
.var_i slots[2] input
.var_s item input = \"sword\"
.text
    IMOVI   i1, 1
    IEXCITE use, i1
    SEXCITE equip, item
    IVGET   i2, slots[1]
    FMOVI   f1, 0.5
    FEXCITE blink, f1
    FLUSH
    HALT
",
    );
    let asm = parse(&src).expect("the source parses");
    let image = generate_image(&asm, &rig()).expect("the source generates");

    // Muscles keep the manifest order and type.
    assert_eq!(image.muscles().len(), 3);
    assert_eq!(image.muscles()[0].ty, MuscleType::F32);
    assert_eq!(image.muscles()[1].ty, MuscleType::I32);
    assert_eq!(image.muscles()[2].ty, MuscleType::String);

    // Read-backs are per type: f32 prefix in sensors_f, i32 prefix in sensors_i.
    assert_eq!(image.name(image.sensors_f()[0].name), "blink");
    assert_eq!(image.name(image.sensors_f()[1].name), "dt");
    assert_eq!(image.name(image.sensors_i()[0].name), "use");
    assert_eq!(image.name(image.sensors_i()[1].name), "tick");

    // `slots[2]` expands to two required inputs; `item` is a defaulted string.
    let ints: Vec<&VarI> = image.vars_i().iter().collect();
    assert_eq!(ints.len(), 2);
    assert_eq!(ints[0].flags, VarFlags::INPUT);
    assert_eq!(ints[1].flags, VarFlags::INPUT);
    let strings: Vec<&VarS> = image.vars_s().iter().collect();
    assert_eq!(strings.len(), 1);
    assert_eq!(strings[0].flags, VarFlags::defaulted_input());
    assert_eq!(image.name(strings[0].text), "sword");

    // `IEXCITE use` (muscle id 1); `SEXCITE equip` (muscle 2, var 0);
    // `IVGET slots[1]` (var 1).
    assert_eq!(image.code()[1].imm, 1);
    assert_eq!(image.code()[2].imm, 2 << 16);
    assert_eq!(image.code()[3].imm, 1);

    let bytes = image.to_bytes();
    let loaded = VerifiedImage::from_bytes(&bytes).expect("the loader accepts the image");
    assert_eq!(loaded.to_bytes(), bytes);
}

#[test]
fn a_mismatched_muscle_type_is_refused() {
    let src = source(".text\n    IEXCITE blink, i1\n    HALT\n");
    let err = generate_image(&parse(&src).expect("parse"), &rig()).expect_err("wrong type");
    assert!(
        matches!(err, ImageGenError::MuscleTypeMismatch { .. }),
        "unexpected: {err}"
    );
}

#[test]
fn a_string_literal_is_not_a_sextcite_operand() {
    let src = source(".text\n    SEXCITE equip, \"sword\"\n    HALT\n");
    assert!(parse(&src).is_err(), "the operand must be a .var_s name");
}

#[test]
fn a_list_index_past_the_end_is_reported() {
    let src = source(".var_i slots[2] input\n.text\n    IVGET i1, slots[2]\n    HALT\n");
    let err = generate_image(&parse(&src).expect("parse"), &rig()).expect_err("out of range");
    assert!(
        matches!(
            err,
            ImageGenError::ListIndexOutOfRange {
                index: 2,
                len: 2,
                ..
            }
        ),
        "unexpected: {err}"
    );
}

#[test]
fn a_list_name_needs_an_index() {
    let src = source(".var_i slots[2] input\n.text\n    IVGET i1, slots\n    HALT\n");
    let err = generate_image(&parse(&src).expect("parse"), &rig()).expect_err("missing index");
    assert!(
        matches!(err, ImageGenError::ListIndexRequired { .. }),
        "unexpected: {err}"
    );
}

#[test]
fn a_rig_sensor_list_is_addressable_by_index() {
    let manifest = r#"{
      "rig": { "name": "lists", "version": 1 },
      "muscles": [],
      "sensors_f": [],
      "sensors_i": ["x", {"name": "inventory", "len": 3}]
    }"#;
    let rig = cyberspine_manifest::from_json(manifest)
        .expect("the list manifest parses")
        .rig;
    let src = source(".text\n    ISENSE i1, inventory[1]\n    HALT\n");
    let image = generate_image(&parse(&src).expect("parse"), &rig).expect("generate");
    assert_eq!(image.code()[0].imm, 2, "x, inventory_0, inventory_1");
}
