//! Typed commands and load-time inputs in the interpreter.

use cyberspine_binfmt::image::{Image, VarFlags};
use cyberspine_binfmt::load::VerifiedImage;
use cyberspine_core::exec::{Coroutine, MuscleCommand, SensorsView, Step};
use cyberspine_core::isa::{Insn, OpCode};
use cyberspine_rig::Name;

fn n(text: &str) -> Name {
    Name::new(text).expect("test name")
}

fn image() -> Image {
    let mut image = Image::new(vec![
        Insn {
            rd: cyberspine_core::isa::register::RegId::new(1).unwrap(),
            imm: 3,
            ..Insn::new(OpCode::Imovi)
        },
        Insn {
            ra: cyberspine_core::isa::register::RegId::new(1).unwrap(),
            imm: 1, // `use` is muscle 1
            ..Insn::new(OpCode::Iexcite)
        },
        Insn {
            imm: 2 << 16, // `equip` is muscle 2, `item` is var_s 0
            ..Insn::new(OpCode::Sexcite)
        },
        Insn::new(OpCode::Flush),
        Insn::new(OpCode::Halt),
    ]);
    image.push_muscle(&n("blink"), cyberspine_rig::MuscleType::F32);
    image.push_muscle(&n("use"), cyberspine_rig::MuscleType::I32);
    image.push_muscle(&n("equip"), cyberspine_rig::MuscleType::String);
    image.push_var_i(&n("slot"), 0, VarFlags::INPUT);
    image.push_var_s(&n("item"), "sword", VarFlags::defaulted_input());
    image
}

#[test]
fn an_input_overrides_the_string_and_fills_the_integer() {
    let image = image();
    let inputs = image
        .resolve_inputs(|name| match name {
            "slot" => Some("7"),
            "item" => Some("bow"),
            _ => None,
        })
        .expect("both inputs supplied");
    let image = VerifiedImage::verify(image).expect("the image is valid");
    let mut instance = Coroutine::with_inputs(
        cyberspine_core::exec::InstanceId::FIRMWARE,
        Box::default(),
        image,
        inputs,
    );

    assert_eq!(
        instance.resume(&SensorsView::new(&[], &[], &[0.0], &[0]), 0, 0.0),
        Step::Halted
    );
    assert_eq!(instance.published(1), Some(MuscleCommand::I32(3)));
    match instance.published(2) {
        Some(MuscleCommand::Str(value)) => assert_eq!(&*value, "bow"),
        other => panic!("expected the overridden string, got {other:?}"),
    }
    assert_eq!(instance.published(0), None, "no f32 muscle was published");
}

#[test]
fn a_required_input_without_a_value_cannot_be_constructed() {
    let error = image()
        .resolve_inputs(|_| None)
        .expect_err("`slot` is required");
    assert!(error.to_string().contains("slot"), "{error}");
}

#[test]
fn the_read_backs_are_per_type() {
    let mut image = Image::new(vec![
        Insn {
            rd: cyberspine_core::isa::register::RegId::new(1).unwrap(),
            imm: 0,
            ..Insn::new(OpCode::Fsense)
        },
        Insn {
            rd: cyberspine_core::isa::register::RegId::new(1).unwrap(),
            imm: 0,
            ..Insn::new(OpCode::Isense)
        },
        Insn::new(OpCode::Halt),
    ]);
    image.push_muscle(&n("blink"), cyberspine_rig::MuscleType::F32);
    image.push_muscle(&n("use"), cyberspine_rig::MuscleType::I32);
    let image = VerifiedImage::verify(image).expect("valid");

    let inputs = image.image().resolve_inputs(|_| None).expect("no inputs");
    let mut instance = Coroutine::with_inputs(
        cyberspine_core::exec::InstanceId::FIRMWARE,
        Box::default(),
        image,
        inputs,
    );
    let f = [0.25];
    assert_eq!(
        instance.resume(&SensorsView::new(&[], &[], &f, &[9]), 0, 0.0),
        Step::Halted
    );
    assert_eq!(
        instance
            .registers()
            .get_f(cyberspine_core::isa::register::RegId::new(1).unwrap()),
        0.25
    );
    assert_eq!(
        instance
            .registers()
            .get_i(cyberspine_core::isa::register::RegId::new(1).unwrap()),
        9
    );
}
