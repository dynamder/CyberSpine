//! End-to-end tests for `--record` and `--replay-run`: a real run writes the
//! tape, and the tape drives a replay with no body.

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

const OTHER: &str = r#"{
  "rig": { "name": "probe", "version": 2 },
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

const SLOW: &str = "\
.layer 10
.clock hz = 500
.fuel 4096
.max_wait 600.0

.text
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

fn run_with(image: &Path, extra: &[&OsStr]) -> Output {
    let mut args = vec![OsStr::new("-i"), image.as_os_str()];
    args.extend_from_slice(extra);
    run(args)
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn code(output: &Output) -> i32 {
    output.status.code().expect("the child exited")
}

/// The `code` of the JSON diagnostic with that code, if the run wrote one.
fn has_code(output: &Output, wanted: &str) -> bool {
    stderr(output).lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line).is_ok_and(|value| value["code"] == wanted)
    })
}

fn record(dir: &Path, image: &Path, ticks: &str) -> PathBuf {
    let tape = dir.join("run.jsonl");
    let recorded = run_with(
        image,
        &[
            OsStr::new("--ticks"),
            OsStr::new(ticks),
            OsStr::new("--unpaced"),
            OsStr::new("--record"),
            tape.as_os_str(),
        ],
    );
    assert_eq!(code(&recorded), 0, "stderr: {}", stderr(&recorded));
    tape
}

/// The trace is the trajectory; a replay must reproduce it byte for byte.
#[test]
fn a_recorded_run_replays_to_the_same_trace() {
    let dir = scratch_dir("replay-trace");
    let image = write_image(&dir, "action.csp", SOURCE, MANIFEST);
    let tape = dir.join("run.jsonl");

    let recorded = run_with(
        &image,
        &[
            OsStr::new("--ticks"),
            OsStr::new("4"),
            OsStr::new("--unpaced"),
            OsStr::new("--trace"),
            OsStr::new("--record"),
            tape.as_os_str(),
        ],
    );
    assert_eq!(code(&recorded), 0, "stderr: {}", stderr(&recorded));
    let trace = stdout(&recorded);
    assert_eq!(trace.lines().count(), 5, "a header and four rows: {trace}");

    let text = fs::read_to_string(&tape).expect("the tape is readable");
    insta::assert_snapshot!("tape_document", text);
    let document: serde_json::Value =
        serde_json::from_str(&text).expect("the tape is one document");
    assert_eq!(document["hz"], 1000);
    assert_eq!(document["rig"].as_str().map(str::len), Some(64));
    assert_eq!(document["vocabulary"]["sensors_f"][0], "smile");
    let sensors = document["sensors"].as_array().expect("sensors is an array");
    assert_eq!(sensors.len(), 4, "one reading per tick: {document}");
    assert_eq!(sensors[0]["f"][0], 0.0);
    assert_eq!(
        document["rulings"].as_array().map(Vec::len),
        Some(0),
        "no ruling was applied: {document}"
    );

    let replayed = run_with(
        &image,
        &[
            OsStr::new("--replay-run"),
            tape.as_os_str(),
            OsStr::new("--trace"),
        ],
    );
    assert_eq!(code(&replayed), 0, "stderr: {}", stderr(&replayed));
    assert_eq!(
        stdout(&replayed),
        trace,
        "the replay is the same trajectory"
    );
}

/// The tape carries the rulings, so a replay settles the same interrupt without
/// an arbiter of its own.
#[test]
fn a_recorded_interrupt_replays_from_the_tape() {
    let dir = scratch_dir("replay-interrupt");
    let image = write_image(&dir, "intr.csp", INTERRUPT, MANIFEST);
    let tape = record(&dir, &image, "3");

    let text = fs::read_to_string(&tape).expect("the tape is readable");
    let document: serde_json::Value =
        serde_json::from_str(&text).expect("the tape is one document");
    let rulings = document["rulings"].as_array().expect("rulings is an array");
    assert_eq!(
        rulings.len(),
        1,
        "the applied ruling is in the tape: {text}"
    );

    let applied = dir.join("applied.jsonl");
    let replayed = run_with(
        &image,
        &[
            OsStr::new("--replay-run"),
            tape.as_os_str(),
            OsStr::new("--decisions"),
            applied.as_os_str(),
            OsStr::new("--json"),
        ],
    );
    assert_eq!(code(&replayed), 0, "stderr: {}", stderr(&replayed));
    assert!(
        stderr(&replayed).contains("\"what\":\"interrupt\""),
        "the replay raised the same interrupt"
    );
    let applied = fs::read_to_string(&applied).expect("the applied rulings are written");
    assert!(
        applied.contains("\"completion\":\"finished\""),
        "the recorded ruling settled the ticket: {applied}"
    );
}

#[test]
fn a_replay_refuses_an_image_from_another_run() {
    let dir = scratch_dir("replay-mismatch");
    let image = write_image(&dir, "action.csp", SOURCE, MANIFEST);
    let other = write_image(&dir, "other.csp", SOURCE, OTHER);
    let slow = write_image(&dir, "slow.csp", SLOW, MANIFEST);
    let tape = record(&dir, &image, "2");

    for other in [&other, &slow] {
        let replayed = run_with(
            other,
            &[
                OsStr::new("--replay-run"),
                tape.as_os_str(),
                OsStr::new("--json"),
            ],
        );
        assert_eq!(code(&replayed), REJECTED, "{}", stderr(&replayed));
        assert!(has_code(&replayed, "rt.replay"), "{}", stderr(&replayed));
    }
}

#[test]
fn a_malformed_tape_is_an_environment_failure() {
    let dir = scratch_dir("replay-bad");
    let image = write_image(&dir, "action.csp", SOURCE, MANIFEST);
    let tape = dir.join("run.jsonl");
    fs::write(&tape, "{ not a tape").expect("the tape writes");

    let output = run_with(
        &image,
        &[
            OsStr::new("--replay-run"),
            tape.as_os_str(),
            OsStr::new("--json"),
        ],
    );
    assert_eq!(code(&output), ENVIRONMENT, "{}", stderr(&output));
    assert!(has_code(&output, "rt.tape"), "{}", stderr(&output));
}

#[test]
fn an_output_may_not_overwrite_what_the_run_reads() {
    let dir = scratch_dir("record-overwrite");
    let image = write_image(&dir, "action.csp", SOURCE, MANIFEST);

    let output = run_with(
        &image,
        &[
            OsStr::new("--ticks"),
            OsStr::new("2"),
            OsStr::new("--unpaced"),
            OsStr::new("--record"),
            image.as_os_str(),
            OsStr::new("--json"),
        ],
    );
    assert_eq!(code(&output), REJECTED, "{}", stderr(&output));
    assert!(
        has_code(&output, "rt.output-overwrite"),
        "{}",
        stderr(&output)
    );

    let tape = record(&dir, &image, "2");
    let output = run_with(
        &image,
        &[
            OsStr::new("--replay-run"),
            tape.as_os_str(),
            OsStr::new("--decisions"),
            tape.as_os_str(),
            OsStr::new("--json"),
        ],
    );
    assert_eq!(code(&output), REJECTED, "{}", stderr(&output));
    assert!(
        has_code(&output, "rt.output-overwrite"),
        "{}",
        stderr(&output)
    );
}
