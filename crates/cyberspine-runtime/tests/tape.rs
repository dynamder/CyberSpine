//! The tape's own contract: what the writer puts in, the reader gets back.

use cyberspine_arbiter::{Completion, Operation, Sensors, TicketId};
use cyberspine_core::rig::{Fingerprint, Name, Rig};
use cyberspine_runtime::tape::SCHEMA;
use cyberspine_runtime::{DecisionRecord, Params, Tape};

fn rig() -> Rig {
    let name = |text: &str| Name::new(text).expect("the test names are identifiers");
    Rig::new("test", 1)
        .muscle_f(name("brow"))
        .sensor_f(name("smile"))
        .sensor_i(name("mode"))
}

fn sensors(f: f32, i: i32) -> Sensors {
    Sensors {
        f: vec![f],
        i: vec![i],
        muscles_f: vec![0.25],
        muscles_i: Vec::new(),
    }
}

fn write(path: &std::path::Path, sensors: &[Sensors]) {
    let vars = Params::from_iter([("target", "sword")]);
    let mut tape = Tape::new(path, 60, Fingerprint([7; 32]), &vars);
    for reading in sensors {
        tape.tick(reading);
    }
    tape.ruling(&DecisionRecord {
        ticket: TicketId::new(1),
        tick: 1,
        operations: vec![Operation::load("next.csp")],
        completion: Completion::Unfinished,
        director: false,
    });
    tape.finish().expect("the tape writes");
}

#[test]
fn a_tape_round_trips() {
    let dir = cyberspine_testkit::scratch_dir("tape-roundtrip");
    let path = dir.join("run.jsonl");
    write(&path, &[sensors(0.5, 1), sensors(0.75, 2)]);

    let tape = Tape::open(&path).expect("the tape reads");
    assert_eq!(tape.hz(), 60);
    assert_eq!(tape.rig(), Fingerprint([7; 32]).to_string());
    assert_eq!(tape.vars().get("target"), Some("sword"));
    assert_eq!(tape.ticks(), 2);

    let (readings, rulings) = tape.into_parts();
    assert_eq!(readings, vec![sensors(0.5, 1), sensors(0.75, 2)]);
    assert_eq!(rulings.len(), 1);
    assert_eq!(rulings[0].ticket, 1);
    assert_eq!(rulings[0].operations, vec![Operation::load("next.csp")]);
}

#[test]
fn a_non_finite_reading_survives_json() {
    let dir = cyberspine_testkit::scratch_dir("tape-non-finite");
    let path = dir.join("run.jsonl");
    let reading = Sensors {
        f: vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY],
        i: vec![0],
        muscles_f: vec![0.0],
        muscles_i: Vec::new(),
    };

    let mut tape = Tape::new(&path, 60, Fingerprint([7; 32]), &Params::default());
    tape.tick(&reading);
    tape.finish().expect("the tape writes");

    let (readings, _) = Tape::open(&path).expect("the tape reads").into_parts();
    let f = &readings[0].f;
    assert!(f[0].is_nan(), "{f:?}");
    assert_eq!(f[1], f32::INFINITY);
    assert_eq!(f[2], f32::NEG_INFINITY);
}

#[test]
fn a_reading_of_another_shape_is_refused() {
    let dir = cyberspine_testkit::scratch_dir("tape-shape");
    let path = dir.join("run.jsonl");
    write(&path, &[sensors(0.5, 1)]);

    let tape = Tape::open(&path).expect("the tape reads");
    let mut narrower = rig();
    narrower.sensors_f.clear();
    let error = tape.check(&narrower).expect_err("the reading is wider");
    assert!(error.to_string().contains("rig"), "{error}");
}

#[test]
fn a_tape_from_another_schema_is_refused() {
    let dir = cyberspine_testkit::scratch_dir("tape-schema");
    let path = dir.join("run.jsonl");
    write(&path, &[sensors(0.0, 0)]);

    let text = std::fs::read_to_string(&path).expect("the tape reads");
    let future = text.replacen(
        &format!("\"schema\":{SCHEMA}"),
        &format!("\"schema\":{}", SCHEMA + 1),
        1,
    );
    std::fs::write(&path, future).expect("the tape writes");

    let error = match Tape::open(&path) {
        Ok(_) => panic!("the schema is not this build's"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("schema"), "{error}");
}
