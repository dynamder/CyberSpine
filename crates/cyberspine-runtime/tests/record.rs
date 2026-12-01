//! The tape's own contract: what a writer puts in, a reader gets back.

use cyberspine_arbiter::{Completion, Operation, Sensors, TicketId, Vocabulary};
use cyberspine_core::rig::Fingerprint;
use cyberspine_runtime::record::SCHEMA;
use cyberspine_runtime::{DecisionRecord, Params, Recording, Tape};

fn vocabulary() -> Vocabulary {
    Vocabulary {
        muscles_f: vec!["brow".into()],
        muscles_i: Vec::new(),
        sensors_f: vec!["smile".into()],
        sensors_i: vec!["mode".into()],
    }
}

fn sensors(f: f32, i: i32) -> Sensors {
    Sensors {
        f: vec![f],
        i: vec![i],
        muscles_f: vec![0.25],
        muscles_i: Vec::new(),
    }
}

fn write(path: &std::path::Path, ticks: &[Sensors]) {
    let vars = Params::from_iter([("target", "sword")]);
    let mut tape =
        Tape::create(path, 60, Fingerprint([7; 32]), &vocabulary(), &vars).expect("the tape opens");
    for (tick, reading) in ticks.iter().enumerate() {
        tape.tick(tick as u64, reading)
            .expect("a tick fits the buffer");
    }
    tape.ruling(&DecisionRecord {
        ticket: TicketId::new(1),
        tick: 1,
        operations: vec![Operation::load("next.csp")],
        completion: Completion::Unfinished,
    })
    .expect("a ruling fits the buffer");
    tape.finish().expect("the tape closes");
}

#[test]
fn a_tape_round_trips() {
    let dir = cyberspine_testkit::scratch_dir("tape-roundtrip");
    let path = dir.join("run.jsonl");
    write(&path, &[sensors(0.5, 1), sensors(0.75, 2)]);

    let recording = Recording::open(&path).expect("the tape reads");
    assert_eq!(recording.hz(), 60);
    assert_eq!(recording.rig(), Fingerprint([7; 32]));
    assert_eq!(recording.vocabulary(), &vocabulary());
    assert_eq!(recording.vars().get("target"), Some("sword"));
    assert_eq!(recording.ticks(), 2);

    let (ticks, rulings, _) = recording.into_parts();
    assert_eq!(ticks[0].sensors.f, vec![0.5]);
    assert_eq!(ticks[0].sensors.i, vec![1]);
    assert_eq!(ticks[1].sensors.f, vec![0.75]);
    assert_eq!(rulings.len(), 1);
    assert_eq!(rulings[0].ticket, 1);
    assert_eq!(rulings[0].tick, 1);
    assert_eq!(rulings[0].operations, vec![Operation::load("next.csp")]);
}

#[test]
fn a_non_finite_reading_survives_json() {
    let dir = cyberspine_testkit::scratch_dir("tape-non-finite");
    let path = dir.join("run.jsonl");
    let mut reading = sensors(0.0, 0);
    reading.f = vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY];
    let mut vocabulary = vocabulary();
    vocabulary.sensors_f = vec!["a".into(), "b".into(), "c".into()];

    let mut tape = Tape::create(
        &path,
        60,
        Fingerprint([7; 32]),
        &vocabulary,
        &Params::default(),
    )
    .expect("the tape opens");
    tape.tick(0, &reading).expect("a tick fits");
    tape.finish().expect("the tape closes");

    let recording = Recording::open(&path).expect("the tape reads");
    let (ticks, _, _) = recording.into_parts();
    let f = &ticks[0].sensors.f;
    assert!(f[0].is_nan(), "{f:?}");
    assert_eq!(f[1], f32::INFINITY);
    assert_eq!(f[2], f32::NEG_INFINITY);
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

    let error = Recording::open(&path).expect_err("the schema is not this build's");
    assert!(error.to_string().contains("schema"), "{error}");
}

#[test]
fn a_tick_out_of_order_is_refused() {
    let dir = cyberspine_testkit::scratch_dir("tape-order");
    let path = dir.join("run.jsonl");
    write(&path, &[sensors(0.0, 0), sensors(1.0, 1)]);

    let text = std::fs::read_to_string(&path).expect("the tape reads");
    let reordered = text.replacen("\"tick\":0", "\"tick\":5", 1);
    std::fs::write(&path, reordered).expect("the tape writes");

    let error = Recording::open(&path).expect_err("the ticks are not consecutive");
    assert!(error.to_string().contains("tick 5"), "{error}");
}
