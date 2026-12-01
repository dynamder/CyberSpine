//! End-to-end tests for `--record` and `--replay-run`: the tape is written by a
//! real run and drives a replay with no body.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use cyberspine_asm::assembler::{generate_image, parse};
use cyberspine_core::binfmt::load::VerifiedImage;
use cyberspine_core::rig::Rig;
use cyberspine_testkit::scratch_dir;

const RUN_LIMIT: Duration = Duration::from_secs(30);
const REJECTED: i32 = 3;
const ENVIRONMENT: i32 = 5;

const MANIFEST: &str = r#"{
  "rig": { "name": "probe", "version": 1 },
  "muscles": [{"name": "brow_l", "type": "f32"}, {"name": "brow_r", "type": "f32"}],
  "sensors_f": ["smile"],
  "sensors_i": ["mode"]
}"#;

const SOURCE: &str = "\
.layer 10
.clock hz = 1000
.fuel 4096
.max_wait 600.0

.text
    FMOVI   f1, 0.5
    FEXCITE brow_l, f1
    FLUSH
    YIELD
    HALT
";

const INTERRUPT: &str = "\
.layer 10
.clock hz = 1000
.fuel 4096
.max_wait 600.0

.text
    INTR    \"stop\"
    HALT
";

fn rig_of(text: &str) -> Rig {
    cyberspine_manifest::from_json(text)
        .expect("the test manifest is valid")
        .rig
}

fn write_image(dir: &Path, name: &str, source: &str, manifest: &str) -> PathBuf {
    let asm = parse(source).expect("the test source parses");
    let image = generate_image(&asm, &rig_of(manifest)).expect("the test source generates");
    let bytes = VerifiedImage::verify(image)
        .expect("the image is valid")
        .to_bytes();
    let path = dir.join(name);
    fs::write(&path, bytes).expect("the image writes");
    path
}

fn run(args: Vec<&OsStr>) -> Output {
    cyberspine_testkit::run_within(OsStr::new(env!("CARGO_BIN_EXE_cyinevm")), &args, RUN_LIMIT)
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn json_record_with_code(text: &str, code: &str) -> serde_json::Value {
    for line in text.lines() {
        let value: serde_json::Value =
            serde_json::from_str(line).unwrap_or_else(|_| panic!("non-json stderr line: {line}"));
        if value["code"] == code {
            return value;
        }
    }
    panic!("no `{code}` record in:\n{text}");
}

fn record(dir: &Path, image: &Path, ticks: &str) -> PathBuf {
    let tape = dir.join("run.jsonl");
    let recorded = run(vec![
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--ticks"),
        OsStr::new(ticks),
        OsStr::new("--unpaced"),
        OsStr::new("--record"),
        tape.as_os_str(),
    ]);
    assert!(recorded.status.success(), "stderr: {}", stderr(&recorded));
    tape
}

/// The trace is the trajectory; a replay must reproduce it byte for byte.
#[test]
fn a_recorded_run_replays_to_the_same_trace() {
    let dir = scratch_dir("replay-trace");
    let image = write_image(&dir, "action.csp", SOURCE, MANIFEST);

    let tape = dir.join("run.jsonl");
    let recorded = run(vec![
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--ticks"),
        OsStr::new("4"),
        OsStr::new("--unpaced"),
        OsStr::new("--trace"),
        OsStr::new("--record"),
        tape.as_os_str(),
    ]);
    assert!(recorded.status.success(), "stderr: {}", stderr(&recorded));
    let trace = stdout(&recorded);
    assert_eq!(trace.lines().count(), 5, "a header and four rows: {trace}");

    let text = fs::read_to_string(&tape).expect("the tape is readable");
    insta::assert_snapshot!("tape_document", text);
    let document: serde_json::Value =
        serde_json::from_str(&text).expect("the tape is one document");
    assert_eq!(document["hz"], 1000);
    assert_eq!(document["rig"].as_str().map(str::len), Some(64));
    assert_eq!(
        document["vocabulary"]["sensors_f"][0], "smile",
        "the tape names the body's slots"
    );
    let records = document["records"].as_array().expect("records is an array");
    assert_eq!(records.len(), 4, "one record per tick: {document}");
    assert_eq!(records[0]["kind"], "tick");

    let replayed = run(vec![
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--replay-run"),
        tape.as_os_str(),
        OsStr::new("--trace"),
    ]);
    assert!(replayed.status.success(), "stderr: {}", stderr(&replayed));
    assert_eq!(
        stdout(&replayed),
        trace,
        "the replay is the same trajectory"
    );
}

/// The tape carries the rulings, so a replay raises and settles the same
/// interrupt without an arbiter of its own.
#[test]
fn a_recorded_interrupt_replays_from_the_tape() {
    let dir = scratch_dir("replay-interrupt");
    let image = write_image(&dir, "intr.csp", INTERRUPT, MANIFEST);
    let tape = record(&dir, &image, "3");

    let text = fs::read_to_string(&tape).expect("the tape is readable");
    assert!(
        text.contains("\"kind\":\"ruling\""),
        "the applied ruling is in the tape: {text}"
    );

    let applied = dir.join("applied.jsonl");
    let replayed = run(vec![
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--replay-run"),
        tape.as_os_str(),
        OsStr::new("--decisions"),
        applied.as_os_str(),
        OsStr::new("--json"),
    ]);
    assert!(replayed.status.success(), "stderr: {}", stderr(&replayed));
    let events = stderr(&replayed);
    assert_eq!(
        events.matches("\"what\":\"interrupt\"").count(),
        1,
        "the replay raised the same interrupt: {events}"
    );

    let applied = fs::read_to_string(&applied).expect("the applied rulings are written");
    assert!(
        applied.contains("\"completion\":\"finished\""),
        "the recorded ruling settled the ticket: {applied}"
    );
}

#[test]
fn a_replay_refuses_an_image_for_another_rig() {
    const OTHER: &str = r#"{
      "rig": { "name": "probe", "version": 2 },
      "muscles": [{"name": "brow_l", "type": "f32"}, {"name": "brow_r", "type": "f32"}],
      "sensors_f": ["smile"],
      "sensors_i": ["mode"]
    }"#;
    let dir = scratch_dir("replay-rig");
    let image = write_image(&dir, "action.csp", SOURCE, MANIFEST);
    let other = write_image(&dir, "other.csp", SOURCE, OTHER);
    let tape = record(&dir, &image, "2");

    let replayed = run(vec![
        OsStr::new("-i"),
        other.as_os_str(),
        OsStr::new("--replay-run"),
        tape.as_os_str(),
        OsStr::new("--json"),
    ]);
    assert_eq!(
        replayed.status.code(),
        Some(REJECTED),
        "{}",
        stderr(&replayed)
    );
    json_record_with_code(&stderr(&replayed), "rt.replay-rig");
}

#[test]
fn a_replay_refuses_an_image_on_another_clock() {
    const SLOW: &str = "\
.layer 10
.clock hz = 500
.fuel 4096
.max_wait 600.0

.text
    YIELD
    HALT
";
    let dir = scratch_dir("replay-hz");
    let image = write_image(&dir, "action.csp", SOURCE, MANIFEST);
    let slow = write_image(&dir, "slow.csp", SLOW, MANIFEST);
    let tape = record(&dir, &image, "2");

    let replayed = run(vec![
        OsStr::new("-i"),
        slow.as_os_str(),
        OsStr::new("--replay-run"),
        tape.as_os_str(),
        OsStr::new("--json"),
    ]);
    assert_eq!(
        replayed.status.code(),
        Some(REJECTED),
        "{}",
        stderr(&replayed)
    );
    json_record_with_code(&stderr(&replayed), "rt.replay-hz");
}

#[test]
fn a_malformed_tape_is_an_environment_failure() {
    let dir = scratch_dir("replay-bad");
    let image = write_image(&dir, "action.csp", SOURCE, MANIFEST);
    let tape = dir.join("run.jsonl");
    fs::write(&tape, "{ not a tape").expect("the tape writes");

    let output = run(vec![
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--replay-run"),
        tape.as_os_str(),
        OsStr::new("--json"),
    ]);
    assert_eq!(
        output.status.code(),
        Some(ENVIRONMENT),
        "{}",
        stderr(&output)
    );
    json_record_with_code(&stderr(&output), "rt.tape");
}

#[test]
fn record_refuses_to_write_over_an_input() {
    let dir = scratch_dir("record-overwrite");
    let image = write_image(&dir, "action.csp", SOURCE, MANIFEST);

    let output = run(vec![
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--ticks"),
        OsStr::new("2"),
        OsStr::new("--unpaced"),
        OsStr::new("--record"),
        image.as_os_str(),
        OsStr::new("--json"),
    ]);
    assert_eq!(output.status.code(), Some(REJECTED), "{}", stderr(&output));
    json_record_with_code(&stderr(&output), "rt.output-overwrite");
}

/// The tape is an input; an output that names it would truncate what the replay
/// is reading.
#[test]
fn a_replay_refuses_to_write_over_its_tape() {
    let dir = scratch_dir("replay-overwrite");
    let image = write_image(&dir, "action.csp", SOURCE, MANIFEST);
    let tape = record(&dir, &image, "2");

    let replayed = run(vec![
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--replay-run"),
        tape.as_os_str(),
        OsStr::new("--decisions"),
        tape.as_os_str(),
        OsStr::new("--json"),
    ]);
    assert_eq!(
        replayed.status.code(),
        Some(REJECTED),
        "{}",
        stderr(&replayed)
    );
    json_record_with_code(&stderr(&replayed), "rt.output-overwrite");
}
