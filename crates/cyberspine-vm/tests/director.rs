//! End-to-end tests for `cyinevm --director` and `--trace-file`.

use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cyberspine_asm::assembler::{generate_image, parse};
use cyberspine_core::binfmt::load::VerifiedImage;
use cyberspine_core::rig::Rig;
use cyberspine_testkit::scratch_dir;
use serde_json::Value;

const RUN_LIMIT: Duration = Duration::from_secs(10);

const MANIFEST: &str = r#"{
  "rig": { "name": "probe", "version": 1 },
  "muscles": [{"name": "brow_l", "type": "f32"}, {"name": "brow_r", "type": "f32"}],
  "sensors_f": ["smile"],
  "sensors_i": ["mode"]
}"#;

const SOURCE: &str = "\
.layer 10
.clock hz = 50
.fuel 4096
.max_wait 600.0
.var_f gain = 1.5
.var_i count = 7
.var_s item input = \"sword\"

.text
    FMOVI   f1, 0.5
    FEXCITE brow_l, f1
    FLUSH
loop:
    YIELD
    JMP     loop
";

const FAULT: &str = "\
.layer 10
.clock hz = 1000
.fuel 8
.max_wait 600.0

.text
forever:
    JMP     forever
";

const SPIN: &str = "\
.layer 10
.clock hz = 50
.fuel 4096
.max_wait 600.0

.text
forever:
    YIELD
    JMP     forever
";

fn scratch(name: &str) -> PathBuf {
    scratch_dir(&format!("runtime/director/{name}"))
}

fn rig_of(text: &str) -> Rig {
    cyberspine_manifest::from_json(text)
        .expect("the test manifest is valid")
        .rig
}

fn write_image(dir: &Path) -> PathBuf {
    write_image_named(dir, "action.csp", SOURCE)
}

fn write_image_named(dir: &Path, name: &str, source: &str) -> PathBuf {
    let asm = parse(source).expect("the test source parses");
    let image = generate_image(&asm, &rig_of(MANIFEST)).expect("the test source generates");
    let bytes = VerifiedImage::verify(image)
        .expect("the image is valid")
        .to_bytes();
    let path = dir.join(name);
    fs::write(&path, bytes).expect("the image writes");
    path
}

fn read_lines(out: impl Read, sender: &Sender<String>) {
    let mut reader = BufReader::new(out);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                let text = String::from_utf8_lossy(&bytes);
                let line = text.trim_end_matches(['\r', '\n']).to_owned();
                if sender.send(line).is_err() {
                    return;
                }
            }
        }
    }
}

/// A child whose stdin stays open, so an unanswered command blocks the run
/// instead of ending it with EOF.
struct Interactive {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    seen: Vec<String>,
    stderr: JoinHandle<Vec<u8>>,
}

impl Interactive {
    fn spawn(args: &[&OsStr]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cyinevm"));
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;

            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            command.creation_flags(CREATE_NEW_PROCESS_GROUP);
        }
        let mut child = command.spawn().expect("cyinevm should spawn");
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let mut stderr = child.stderr.take().expect("stderr is piped");
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || read_lines(stdout, &sender));
        let stderr = thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stderr.read_to_end(&mut bytes);
            bytes
        });
        Self {
            child,
            stdin: Some(stdin),
            lines,
            seen: Vec::new(),
            stderr,
        }
    }

    fn send(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin is still open");
        stdin
            .write_all(line.as_bytes())
            .expect("stdin accepts the input");
        stdin.flush().expect("stdin flushes");
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    fn next_line(&mut self, what: &str) -> String {
        let line = match self.lines.recv_timeout(RUN_LIMIT) {
            Ok(line) => line,
            Err(error) => {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("no {what} within {RUN_LIMIT:?} ({error}): {:?}", self.seen);
            }
        };
        self.seen.push(line.clone());
        line
    }

    fn finish(mut self) -> Output {
        let deadline = Instant::now() + RUN_LIMIT;
        loop {
            if self
                .child
                .try_wait()
                .expect("the child is waitable")
                .is_some()
            {
                break;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("cyinevm did not exit within {RUN_LIMIT:?}: {:?}", self.seen);
            }
            thread::sleep(Duration::from_millis(5));
        }
        let status = self.child.wait().expect("the child is waitable");
        self.seen.extend(self.lines.iter());
        let stderr = self.stderr.join().expect("the stderr reader finishes");
        let mut stdout = self.seen.join("\n");
        if !stdout.is_empty() {
            stdout.push('\n');
        }
        Output {
            status,
            stdout: stdout.into_bytes(),
            stderr,
        }
    }
}

#[cfg(unix)]
fn interrupt(child: &Child) {
    let signal = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .expect("kill runs");
    assert!(signal.success(), "the test could not signal the run");
}

#[cfg(windows)]
fn interrupt(child: &Child) {
    const CTRL_BREAK_EVENT: u32 = 1;

    unsafe extern "system" {
        fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
    }

    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) };
    assert_eq!(
        sent,
        1,
        "the test could not signal the run: {}",
        std::io::Error::last_os_error()
    );
}

fn run_with_input(args: &[&OsStr], input: impl AsRef<[u8]>) -> Output {
    let input = input.as_ref();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cyinevm"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("cyinevm should spawn");
    {
        let mut stdin = child.stdin.take().expect("stdin is piped");
        if !input.is_empty() {
            stdin.write_all(input).expect("stdin accepts the input");
        }
    }
    let mut out = child.stdout.take().expect("stdout is piped");
    let mut err = child.stderr.take().expect("stderr is piped");
    let read_out = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = out.read_to_end(&mut bytes);
        bytes
    });
    let read_err = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = err.read_to_end(&mut bytes);
        bytes
    });

    let deadline = Instant::now() + RUN_LIMIT;
    loop {
        if child.try_wait().expect("the child is waitable").is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("cyinevm did not exit within {RUN_LIMIT:?}: {args:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    Output {
        status: child.wait().expect("the child is waitable"),
        stdout: read_out.join().expect("the stdout reader finishes"),
        stderr: read_err.join().expect("the stderr reader finishes"),
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn director_lines(output: &Output) -> Vec<Value> {
    stdout(output)
        .lines()
        .map(|line| {
            let value: Value = serde_json::from_str(line)
                .unwrap_or_else(|_| panic!("non-JSON stdout line: {line}"));
            assert_eq!(value["kind"], "director", "line: {line}");
            value
        })
        .collect()
}

#[test]
fn state_answers_with_the_run_snapshot() {
    let dir = scratch("state");
    let image = write_image(&dir);

    let output = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--director"),
            OsStr::new("--ticks"),
            OsStr::new("20"),
        ],
        "{\"cmd\":\"state\",\"id\":\"s1\"}\n",
    );

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let lines = director_lines(&output);
    assert_eq!(lines.len(), 1, "stdout: {}", stdout(&output));

    let response = &lines[0];
    assert_eq!(response["schema"], 1);
    assert_eq!(response["cmd"], "state");
    assert_eq!(response["id"], "s1");
    assert_eq!(response["ok"], true);
    let tick = response["tick"].as_u64().expect("a tick");
    assert_eq!(response["state"]["tick"], tick);
    assert_eq!(response["state"]["hz"], 50);

    let instances = response["state"]["instances"]
        .as_array()
        .expect("instances");
    assert_eq!(instances.len(), 1);
    let instance = &instances[0];
    assert_eq!(instance["id"], 0);
    assert_eq!(instance["action"], image.display().to_string());
    assert_eq!(instance["layer"], 10);
    assert_eq!(instance["status"], "suspended");
    assert_eq!(instance["vars"]["f"], serde_json::json!([1.5]));
    assert_eq!(instance["vars"]["i"], serde_json::json!([7]));
    assert_eq!(instance["vars"]["s"], serde_json::json!(["sword"]));

    let sensors = &response["state"]["sensors"];
    assert_eq!(sensors["f"].as_array().map(Vec::len), Some(1));
    assert_eq!(sensors["i"].as_array().map(Vec::len), Some(1));
    assert_eq!(sensors["muscles_f"].as_array().map(Vec::len), Some(2));
    assert_eq!(sensors["muscles_i"].as_array().map(Vec::len), Some(0));
    assert_no_keys(response, &["paused", "ended", "outcome"]);
}

#[test]
fn a_malformed_line_fails_once_and_the_run_continues() {
    let dir = scratch("malformed");
    let image = write_image(&dir);

    let output = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--director"),
            OsStr::new("--ticks"),
            OsStr::new("20"),
        ],
        "not json\n[1,2]\n{\"cmd\":\"state\"}\n",
    );

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let lines = director_lines(&output);
    let failures: Vec<&Value> = lines.iter().filter(|line| line["ok"] == false).collect();
    let states: Vec<&Value> = lines
        .iter()
        .filter(|line| line["ok"] == true && line["cmd"] == "state")
        .collect();
    assert_eq!(failures.len(), 2, "stdout: {}", stdout(&output));
    assert_eq!(states.len(), 1, "stdout: {}", stdout(&output));
    for failure in failures {
        assert_eq!(failure["error"]["code"], "rt.director-bad-request");
        assert!(
            failure["error"]["message"]
                .as_str()
                .is_some_and(|m| !m.is_empty()),
            "failure: {failure}"
        );
    }
}

#[test]
fn an_unknown_command_fails_without_stopping_the_run() {
    let dir = scratch("unknown-command");
    let image = write_image(&dir);

    let output = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--director"),
            OsStr::new("--ticks"),
            OsStr::new("20"),
        ],
        "{\"cmd\":\"switch\",\"id\":4,\"action\":\"x\"}\n{\"cmd\":\"state\",\"id\":\"s\"}\n",
    );

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let lines = director_lines(&output);
    assert_eq!(lines.len(), 2, "stdout: {}", stdout(&output));
    let failure = &lines[0];
    assert_eq!(failure["ok"], false);
    assert_eq!(failure["cmd"], "switch");
    assert_eq!(failure["id"], 4);
    assert_eq!(failure["error"]["code"], "rt.director-unknown-command");
    assert!(
        failure["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("switch")),
        "failure: {failure}"
    );
    assert_eq!(lines[1]["ok"], true);
    assert_eq!(lines[1]["cmd"], "state");
    assert_eq!(lines[1]["id"], "s");
}

#[test]
fn stdin_eof_ends_commands_but_not_the_run() {
    let dir = scratch("eof");
    let image = write_image(&dir);

    let output = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--director"),
            OsStr::new("--ticks"),
            OsStr::new("5"),
            OsStr::new("--report"),
            OsStr::new("json"),
        ],
        "",
    );

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let lines: Vec<Value> = stdout(&output)
        .lines()
        .map(|line| serde_json::from_str(line).expect("stdout is JSON Lines"))
        .collect();
    assert_eq!(lines.len(), 1, "stdout: {}", stdout(&output));
    assert_eq!(lines[0]["kind"], "run");
    assert_eq!(lines[0]["ticks"], 5);
}

#[test]
fn trace_file_is_pure_tsv_and_stdout_is_only_director_lines() {
    let dir = scratch("trace-file");
    let image = write_image(&dir);
    let trace = dir.join("trace.tsv");

    let output = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--director"),
            OsStr::new("--ticks"),
            OsStr::new("20"),
            OsStr::new("--trace-file"),
            trace.as_os_str(),
        ],
        "{\"cmd\":\"state\"}\n",
    );

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let rows: Vec<String> = fs::read_to_string(&trace)
        .expect("the trace file is written")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(rows[0], "tick\tbrow_l\tbrow_r");
    assert_eq!(rows.len(), 21, "rows: {rows:?}");
    for (index, row) in rows.iter().enumerate().skip(1) {
        let columns: Vec<&str> = row.split('\t').collect();
        assert_eq!(columns.len(), 3, "row: {row}");
        assert_eq!(columns[0], index.saturating_sub(1).to_string());
    }

    let stdout = stdout(&output);
    assert!(!stdout.contains("tick\t"), "stdout: {stdout}");
    let lines = director_lines(&output);
    assert!(
        lines
            .iter()
            .any(|line| line["ok"] == true && line["cmd"] == "state"),
        "stdout: {stdout}"
    );
}

#[test]
fn director_and_trace_share_stdout_as_tagged_lines() {
    let dir = scratch("shared-stdout");
    let image = write_image(&dir);

    let output = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--director"),
            OsStr::new("--ticks"),
            OsStr::new("10"),
            OsStr::new("--trace"),
        ],
        "{\"cmd\":\"state\"}\n",
    );

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let text = stdout(&output);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines.first().copied(),
        Some("tick\tbrow_l\tbrow_r"),
        "stdout: {text}"
    );
    let mut rows = 0u64;
    let mut answered = 0usize;
    for line in &lines[1..] {
        if line.starts_with('{') {
            let value: Value = serde_json::from_str(line).expect("director lines are JSON");
            assert_eq!(value["kind"], "director", "line: {line}");
            assert_eq!(value["ok"], true, "line: {line}");
            assert_eq!(value["cmd"], "state", "line: {line}");
            let tick = value["tick"].as_u64().expect("a tick");
            assert_eq!(
                tick, rows,
                "a response written at tick {tick} follows {rows} trace rows: {text}"
            );
            answered += 1;
        } else {
            let columns: Vec<&str> = line.split('\t').collect();
            assert_eq!(columns.len(), 3, "row: {line}");
            assert_eq!(columns[0], rows.to_string(), "row: {line}");
            assert_eq!(columns[1], "0.5", "row: {line}");
            assert_eq!(columns[2], "-", "row: {line}");
            rows += 1;
        }
    }
    assert_eq!(rows, 10, "stdout: {text}");
    assert_eq!(answered, 1, "stdout: {text}");
}

#[test]
fn stdout_is_unchanged_when_the_director_is_off() {
    let dir = scratch("director-off");
    let image = write_image(&dir);

    let output = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--ticks"),
            OsStr::new("3"),
            OsStr::new("--unpaced"),
            OsStr::new("--trace"),
        ],
        "",
    );

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "tick\tbrow_l\tbrow_r\n0\t0.5\t-\n1\t0.5\t-\n2\t0.5\t-\n"
    );
}

#[test]
fn trace_and_trace_file_are_exclusive() {
    let dir = scratch("trace-conflict");
    let image = write_image(&dir);
    let trace = dir.join("trace.tsv");

    let output = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--ticks"),
            OsStr::new("1"),
            OsStr::new("--trace"),
            OsStr::new("--trace-file"),
            trace.as_os_str(),
        ],
        "",
    );

    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
}

#[test]
fn trace_file_collisions_are_rejected_before_writing() {
    let dir = scratch("trace-output-guard");
    let image = write_image(&dir);
    let before = fs::read(&image).expect("the image is readable");

    let overwrite = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--ticks"),
            OsStr::new("1"),
            OsStr::new("--unpaced"),
            OsStr::new("--trace-file"),
            image.as_os_str(),
        ],
        "",
    );
    assert_eq!(
        overwrite.status.code(),
        Some(3),
        "stderr: {}",
        stderr(&overwrite)
    );
    assert!(stderr(&overwrite).contains("rt.output-overwrite"));
    assert_eq!(
        fs::read(&image).expect("the image is still readable"),
        before,
        "the input image was not truncated"
    );

    let shared = dir.join("shared");
    let conflict = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--ticks"),
            OsStr::new("1"),
            OsStr::new("--unpaced"),
            OsStr::new("--decisions"),
            shared.as_os_str(),
            OsStr::new("--trace-file"),
            shared.as_os_str(),
        ],
        "",
    );
    assert_eq!(
        conflict.status.code(),
        Some(3),
        "stderr: {}",
        stderr(&conflict)
    );
    assert!(stderr(&conflict).contains("rt.output-conflict"));
    assert!(!shared.exists(), "neither output was created");
}

fn run_director(image: &Path, ticks: &str, input: impl AsRef<[u8]>) -> Output {
    run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--director"),
            OsStr::new("--ticks"),
            OsStr::new(ticks),
        ],
        input,
    )
}

fn assert_no_keys(value: &Value, keys: &[&str]) {
    match value {
        Value::Object(map) => {
            for key in keys {
                assert!(!map.contains_key(*key), "unexpected `{key}` in {value}");
            }
            for child in map.values() {
                assert_no_keys(child, keys);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_keys(item, keys);
            }
        }
        _ => {}
    }
}

#[test]
fn zero_ticks_answers_the_queued_state() {
    let dir = scratch("zero-ticks");
    let image = write_image(&dir);

    let output = run_director(&image, "0", "{\"cmd\":\"state\"}\n");

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let lines = director_lines(&output);
    assert_eq!(lines.len(), 1, "stdout: {}", stdout(&output));
    assert_eq!(lines[0]["ok"], true);
    assert_eq!(lines[0]["cmd"], "state");
    assert_eq!(lines[0]["tick"], 0);
    assert_eq!(lines[0]["state"]["tick"], 0);
}

#[test]
fn one_tick_answers_the_queued_state() {
    let dir = scratch("one-tick");
    let image = write_image(&dir);

    let output = run_director(&image, "1", "{\"cmd\":\"state\"}\n");

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let lines = director_lines(&output);
    assert_eq!(lines.len(), 1, "stdout: {}", stdout(&output));
    assert_eq!(lines[0]["ok"], true);
    assert_eq!(lines[0]["cmd"], "state");
    let tick = lines[0]["tick"].as_u64().expect("a tick");
    assert!(tick <= 1, "tick: {tick}");
    assert_eq!(lines[0]["state"]["tick"], tick);
}

#[test]
fn a_piped_script_is_answered_in_full() {
    let dir = scratch("script");
    let image = write_image(&dir);
    let input = "{\"cmd\":\"state\",\"id\":1}\n{\"cmd\":\"state\",\"id\":2}\n{\"cmd\":\"state\",\"id\":3}\n";

    let output = run_director(&image, "2", input);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let lines = director_lines(&output);
    assert_eq!(lines.len(), 3, "stdout: {}", stdout(&output));
    let ids: Vec<Option<u64>> = lines.iter().map(|line| line["id"].as_u64()).collect();
    assert_eq!(ids, vec![Some(1), Some(2), Some(3)]);
    for line in &lines {
        assert_eq!(line["ok"], true, "line: {line}");
        assert!(line["tick"].as_u64().is_some(), "line: {line}");
    }
}

#[test]
fn failure_responses_carry_the_tick_and_the_run_continues() {
    let dir = scratch("failure-tick");
    let image = write_image(&dir);
    let input =
        "{\"id\":\"missing\"}\n{\"cmd\":4,\"id\":\"type\"}\n{\"cmd\":\"state\",\"id\":\"state\"}\n";

    let output = run_director(&image, "0", input);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let lines = director_lines(&output);
    assert_eq!(lines.len(), 3, "stdout: {}", stdout(&output));
    for (line, id) in lines.iter().zip(["missing", "type", "state"]) {
        assert_eq!(line["id"], id, "line: {line}");
        assert_eq!(line["tick"], 0, "line: {line}");
    }
    let missing = &lines[0];
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["error"]["code"], "rt.director-bad-request");
    assert!(
        missing["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("missing")),
        "failure: {missing}"
    );
    let wrong_type = &lines[1];
    assert_eq!(wrong_type["ok"], false);
    assert_eq!(wrong_type["error"]["code"], "rt.director-bad-request");
    assert!(
        wrong_type["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("cmd")),
        "failure: {wrong_type}"
    );
    assert_eq!(lines[2]["ok"], true);
    assert_eq!(lines[2]["cmd"], "state");
}

#[test]
fn a_faulted_run_answers_a_queued_state() {
    let dir = scratch("fault-state");
    let image = write_image_named(&dir, "fault.csp", FAULT);
    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("1"),
        OsStr::new("--unpaced"),
        OsStr::new("--trace"),
    ]);

    let mut trace = Vec::new();
    loop {
        let line = run.next_line("the faulting trace row");
        let faulted = line.starts_with("0\t");
        trace.push(line);
        if faulted {
            break;
        }
    }
    assert_eq!(trace[0], "tick\tbrow_l\tbrow_r", "trace: {trace:?}");

    run.send("{\"cmd\":\"state\",\"id\":\"after-fault\"}\n");
    run.close_stdin();
    let output = run.finish();

    assert_eq!(output.status.code(), Some(4), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("fuel exhausted"),
        "stderr: {}",
        stderr(&output)
    );

    let responses: Vec<Value> = stdout(&output)
        .lines()
        .filter(|line| line.starts_with('{'))
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|_| panic!("non-JSON stdout line: {line}"))
        })
        .collect();
    assert_eq!(responses.len(), 1, "stdout: {}", stdout(&output));
    let response = &responses[0];
    assert_eq!(response["kind"], "director");
    assert_eq!(response["ok"], true);
    assert_eq!(response["cmd"], "state");
    assert_eq!(response["id"], "after-fault");
    assert_eq!(response["tick"], 1);
    assert_eq!(response["state"]["tick"], 1);
}

#[test]
fn ctrl_c_stops_without_waiting_for_stdin_eof() {
    let dir = scratch("ctrl-c-stdin-open");
    let image = write_image_named(&dir, "spin.csp", SPIN);
    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("200"),
    ]);

    run.send("{\"cmd\":\"state\",\"id\":\"running\"}\n");
    let line = run.next_line("the running state");
    let response: Value = serde_json::from_str(&line).expect("the state response is JSON");
    assert_eq!(response["ok"], true, "line: {line}");
    assert_eq!(response["id"], "running", "line: {line}");

    interrupt(&run.child);
    let output = run.finish();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let lines = director_lines(&output);
    assert_eq!(lines.len(), 1, "stdout: {}", stdout(&output));
    assert_eq!(lines[0]["id"], "running");
}

#[test]
fn ctrl_c_breaks_the_post_run_wait() {
    let dir = scratch("ctrl-c-post-run");
    let image = write_image_named(&dir, "spin.csp", SPIN);
    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("1"),
    ]);

    run.send("{\"cmd\":\"state\",\"id\":\"before\"}\n");
    let line = run.next_line("the queued state");
    let response: Value = serde_json::from_str(&line).expect("the state response is JSON");
    assert_eq!(response["ok"], true, "line: {line}");
    assert_eq!(response["id"], "before", "line: {line}");

    thread::sleep(Duration::from_millis(200));
    interrupt(&run.child);
    let output = run.finish();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let lines = director_lines(&output);
    assert_eq!(lines.len(), 1, "stdout: {}", stdout(&output));
    assert_eq!(lines[0]["id"], "before");
}

#[test]
fn an_invalid_utf8_line_fails_once_and_reading_continues() {
    let dir = scratch("invalid-utf8");
    let image = write_image(&dir);
    let mut input = b"not \xff utf8\n".to_vec();
    input.extend_from_slice(b"{\"cmd\":\"state\",\"id\":\"after\"}\n");

    let output = run_director(&image, "1", input);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let lines = director_lines(&output);
    assert_eq!(lines.len(), 2, "stdout: {}", stdout(&output));
    assert_eq!(lines[0]["ok"], false);
    assert_eq!(lines[0]["error"]["code"], "rt.director-bad-request");
    assert!(lines[0]["tick"].as_u64().is_some(), "line: {}", lines[0]);
    assert_eq!(lines[1]["ok"], true);
    assert_eq!(lines[1]["cmd"], "state");
    assert_eq!(lines[1]["id"], "after");
}
