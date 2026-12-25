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

const OTHER: &str = "\
.layer 10
.clock hz = 50
.fuel 4096
.max_wait 600.0

.text
loop:
    FMOVI   f1, 0.9
    FEXCITE brow_l, f1
    FLUSH
    YIELD
    JMP     loop
";

const PARAM: &str = "\
.layer 10
.clock hz = 50
.fuel 4096
.max_wait 600.0
.var_i slot input = 1

.text
loop:
    FMOVI   f1, 0.25
    FEXCITE brow_l, f1
    FLUSH
    YIELD
    JMP     loop
";

const INTERRUPTING: &str = "\
.layer 10
.clock hz = 50
.fuel 4096
.max_wait 600.0

.text
    YIELD
    YIELD
    YIELD
    YIELD
    YIELD
    YIELD
    YIELD
    YIELD
    INTR    \"stop\"
    HALT
";

const OTHER_RIG: &str = r#"{
  "rig": { "name": "probe", "version": 2 },
  "muscles": [{"name": "brow_l", "type": "f32"}, {"name": "brow_r", "type": "f32"}, {"name": "brow_c", "type": "f32"}],
  "sensors_f": ["smile"],
  "sensors_i": ["mode"]
}"#;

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
    write_image_with(dir, name, source, MANIFEST)
}

fn write_image_with(dir: &Path, name: &str, source: &str, manifest: &str) -> PathBuf {
    let asm = parse(source).expect("the test source parses");
    let image = generate_image(&asm, &rig_of(manifest)).expect("the test source generates");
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

    assert_eq!(response["state"]["paused"], false);
    assert_eq!(response["state"]["ended"], false);
    assert!(response["state"]["outcome"].is_null());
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
        "{\"cmd\":\"jump\",\"id\":4,\"action\":\"x\"}\n{\"cmd\":\"state\",\"id\":\"s\"}\n",
    );

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let lines = director_lines(&output);
    assert_eq!(lines.len(), 2, "stdout: {}", stdout(&output));
    let failure = &lines[0];
    assert_eq!(failure["ok"], false);
    assert_eq!(failure["cmd"], "jump");
    assert_eq!(failure["id"], 4);
    assert_eq!(failure["error"]["code"], "rt.director-unknown-command");
    assert!(
        failure["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("jump")),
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

fn exchange(run: &mut Interactive, command: &str, what: &str) -> Value {
    run.send(command);
    let line = run.next_line(what);
    serde_json::from_str(&line).unwrap_or_else(|_| panic!("non-JSON stdout line: {line}"))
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
    assert_eq!(response["state"]["paused"], false);
    assert_eq!(response["state"]["ended"], true);
    assert_eq!(response["state"]["outcome"], "faulted");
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

#[test]
fn switch_and_param_start_actions_as_rulings() {
    let dir = scratch("switch-param");
    let image = write_image(&dir);
    write_image_named(&dir, "act.csp", PARAM);

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("40"),
    ]);

    let switched = exchange(
        &mut run,
        "{\"cmd\":\"switch\",\"action\":\"act.csp\",\"id\":\"sw\"}\n",
        "the switch response",
    );
    assert_eq!(switched["ok"], true, "{switched}");
    assert_eq!(switched["cmd"], "switch");
    assert_eq!(switched["id"], "sw");
    assert_eq!(switched["action"], "act.csp");
    let switch_tick = switched["tick"].as_u64().expect("a tick");
    assert!(switch_tick >= 1, "{switched}");
    assert!(switched["ticket"].as_u64().is_some(), "{switched}");
    let switched_id = switched["instance"].as_u64().expect("the new instance id");

    let state = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s1\"}\n",
        "the state after switch",
    );
    let instances = state["state"]["instances"].as_array().expect("instances");
    assert_eq!(
        instances.len(),
        1,
        "the switch stops the old instance: {state}"
    );
    let target = &instances[0];
    assert_eq!(target["id"], serde_json::json!(switched_id), "{target}");
    assert_eq!(target["action"], "act.csp", "{target}");
    assert_eq!(target["vars"]["i"], serde_json::json!([1]), "{target}");
    let target_id = target["id"].as_u64().expect("an id");

    let param = format!(
        "{{\"cmd\":\"param\",\"instance\":{target_id},\"params\":{{\"slot\":9}},\"id\":\"p\"}}\n"
    );
    let restarted = exchange(&mut run, &param, "the param response");
    assert_eq!(restarted["ok"], true, "{restarted}");
    assert_eq!(restarted["cmd"], "param");
    assert_eq!(restarted["id"], "p");
    assert_eq!(restarted["action"], "act.csp");
    let restarted_id = restarted["instance"].as_u64().expect("the new instance id");
    assert_ne!(restarted_id, target_id, "{restarted}");
    assert!(
        restarted["tick"].as_u64().expect("a tick") > switch_tick,
        "{restarted}"
    );

    let state = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s2\"}\n",
        "the state after param",
    );
    let instances = state["state"]["instances"].as_array().expect("instances");
    assert_eq!(instances.len(), 1, "the param replaces the target: {state}");
    let fresh = &instances[0];
    assert_eq!(fresh["action"], "act.csp", "{fresh}");
    assert_eq!(fresh["id"], serde_json::json!(restarted_id), "{fresh}");
    assert_eq!(fresh["vars"]["i"], serde_json::json!([9]), "{fresh}");

    run.close_stdin();
    let output = run.finish();
    assert!(output.status.success(), "stderr: {}", stderr(&output));
}

#[test]
fn a_switch_without_actions_fails_once_and_the_run_continues() {
    let dir = scratch("switch-no-actions");
    let image = write_image(&dir);

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("40"),
    ]);

    let failure = exchange(
        &mut run,
        "{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"sw\"}\n",
        "the switch failure",
    );
    assert_eq!(failure["ok"], false, "{failure}");
    assert_eq!(failure["cmd"], "switch");
    assert_eq!(failure["id"], "sw");
    assert_eq!(failure["error"]["code"], "rt.director-no-actions");
    assert!(
        failure["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("actions") && message.contains("stopped")),
        "{failure}"
    );
    assert!(
        failure["tick"].as_u64().is_some_and(|tick| tick >= 1),
        "{failure}"
    );

    let state = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s\"}\n",
        "the state after the failure",
    );
    assert_eq!(state["ok"], true, "{state}");
    assert_eq!(
        state["state"]["instances"].as_array().map(Vec::len),
        Some(0),
        "the failed load is fail-closed: {state}"
    );

    run.close_stdin();
    let output = run.finish();
    assert!(output.status.success(), "stderr: {}", stderr(&output));
}

#[test]
fn an_unknown_action_and_a_failing_load_are_answered() {
    let dir = scratch("switch-load-errors");
    let image = write_image(&dir);
    write_image_with(&dir, "bad.csp", SOURCE, OTHER_RIG);

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("40"),
    ]);

    let unknown = exchange(
        &mut run,
        "{\"cmd\":\"switch\",\"action\":\"absent.csp\",\"instance\":0,\"id\":\"u\"}\n",
        "the unknown-action failure",
    );
    assert_eq!(unknown["ok"], false, "{unknown}");
    assert_eq!(unknown["cmd"], "switch");
    assert_eq!(unknown["id"], "u");
    assert_eq!(unknown["error"]["code"], "rt.director-unknown-action");
    assert!(
        unknown["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("absent.csp") && message.contains("stopped")),
        "{unknown}"
    );

    let failed = exchange(
        &mut run,
        "{\"cmd\":\"switch\",\"action\":\"bad.csp\",\"instance\":1,\"id\":\"b\"}\n",
        "the load failure",
    );
    assert_eq!(failed["ok"], false, "{failed}");
    assert_eq!(failed["cmd"], "switch");
    assert_eq!(failed["id"], "b");
    assert_eq!(failed["error"]["code"], "rt.director-load-failed");
    assert!(
        failed["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("muscles_f") && message.contains("stopped")),
        "{failed}"
    );

    let state = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s\"}\n",
        "the state after the failures",
    );
    assert_eq!(state["ok"], true, "{state}");
    assert_eq!(
        state["state"]["instances"].as_array().map(Vec::len),
        Some(0),
        "both targets stopped fail-closed: {state}"
    );

    run.close_stdin();
    let output = run.finish();
    assert!(output.status.success(), "stderr: {}", stderr(&output));
}

#[test]
fn an_ambiguous_instance_is_answered_with_the_live_ids() {
    let dir = scratch("director-ambiguous");
    let image = write_image(&dir);
    write_image_named(&dir, "act.csp", PARAM);

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("40"),
    ]);

    for (command, cmd) in [
        (
            "{\"cmd\":\"param\",\"params\":{\"slot\":9},\"id\":\"p\"}\n",
            "param",
        ),
        (
            "{\"cmd\":\"switch\",\"action\":\"act.csp\",\"id\":\"sw2\"}\n",
            "switch",
        ),
    ] {
        let failure = exchange(&mut run, command, "the ambiguous-instance failure");
        assert_eq!(failure["ok"], false, "{failure}");
        assert_eq!(failure["cmd"], cmd);
        assert_eq!(failure["error"]["code"], "rt.director-instance");
        let message = failure["error"]["message"].as_str().expect("a message");
        assert!(
            message.contains("0") && message.contains("1") && message.contains("instance"),
            "{failure}"
        );
    }

    let state = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s\"}\n",
        "the state after the failures",
    );
    assert_eq!(state["ok"], true, "{state}");

    run.close_stdin();
    let output = run.finish();
    assert!(output.status.success(), "stderr: {}", stderr(&output));
}

#[test]
fn a_ruling_queued_after_the_run_ends_is_answered_unapplied() {
    let dir = scratch("switch-unapplied");
    let image = write_image(&dir);

    let output = run_director(
        &image,
        "0",
        "{\"cmd\":\"switch\",\"action\":\"x.csp\",\"id\":\"sw\"}\n{\"cmd\":\"state\",\"id\":\"s\"}\n",
    );

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let lines = director_lines(&output);
    assert_eq!(lines.len(), 2, "stdout: {}", stdout(&output));
    assert_eq!(lines[0]["ok"], false, "{}", lines[0]);
    assert_eq!(lines[0]["cmd"], "switch");
    assert_eq!(lines[0]["id"], "sw");
    assert_eq!(lines[0]["error"]["code"], "rt.director-unapplied");
    assert_eq!(lines[0]["tick"], 0);
    assert_eq!(lines[1]["ok"], true);
    assert_eq!(lines[1]["cmd"], "state");
}

#[test]
fn malformed_switch_and_param_commands_fail_once() {
    let dir = scratch("switch-parse");
    let image = write_image(&dir);

    let input = "{\"cmd\":\"switch\"}\n{\"cmd\":\"switch\",\"action\":2}\n{\"cmd\":\"param\"}\n{\"cmd\":\"param\",\"params\":[]}\n{\"cmd\":\"param\",\"params\":{\"a\":null}}\n{\"cmd\":\"param\",\"params\":{},\"instance\":-1}\n{\"cmd\":\"state\",\"id\":\"s\"}\n";
    let output = run_director(&image, "0", input);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let lines = director_lines(&output);
    assert_eq!(lines.len(), 7, "stdout: {}", stdout(&output));
    for line in &lines[..6] {
        assert_eq!(line["ok"], false, "{line}");
        assert_eq!(line["error"]["code"], "rt.director-bad-request");
    }
    assert_eq!(lines[0]["cmd"], "switch");
    assert_eq!(lines[2]["cmd"], "param");
    assert_eq!(lines[6]["ok"], true);
    assert_eq!(lines[6]["cmd"], "state");
}

#[test]
fn a_recorded_director_switch_replays_to_the_same_trace() {
    let dir = scratch("switch-replay");
    let image = write_image(&dir);
    write_image_named(&dir, "other.csp", OTHER);
    let trace = dir.join("recorded.tsv");
    let tape = dir.join("run.jsonl");
    let decisions = dir.join("decisions.jsonl");

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("20"),
        OsStr::new("--trace-file"),
        trace.as_os_str(),
        OsStr::new("--record"),
        tape.as_os_str(),
        OsStr::new("--decisions"),
        decisions.as_os_str(),
    ]);
    let switched = exchange(
        &mut run,
        "{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"sw\"}\n",
        "the switch response",
    );
    assert_eq!(switched["ok"], true, "{switched}");
    run.close_stdin();
    let recorded = run.finish();
    assert!(recorded.status.success(), "stderr: {}", stderr(&recorded));

    let recorded_trace = fs::read_to_string(&trace).expect("the trace writes");
    let rows: Vec<&str> = recorded_trace.lines().collect();
    assert_eq!(rows[0], "tick\tbrow_l\tbrow_r", "{recorded_trace}");
    assert_eq!(
        rows[1], "0\t0.5\t-",
        "the first action was running: {recorded_trace}"
    );
    assert!(
        rows.last().is_some_and(|row| row.ends_with("\t0.9\t-")),
        "the switched action took over: {recorded_trace}"
    );

    let text = fs::read_to_string(&tape).expect("the tape reads");
    let document: Value = serde_json::from_str(&text).expect("the tape is one document");
    assert_eq!(document["schema"], 1, "{text}");
    let rulings = document["rulings"].as_array().expect("rulings is an array");
    assert_eq!(rulings.len(), 1, "the switch is recorded: {text}");
    assert_eq!(rulings[0]["director"], true, "{text}");
    assert_eq!(rulings[0]["operations"][0]["load"]["action"], "other.csp");
    assert_eq!(rulings[0]["operations"][1]["stop"]["instance"], 0, "{text}");

    let log = fs::read_to_string(&decisions).expect("the decisions log reads");
    assert!(log.contains("\"kind\":\"ruling\""), "{log}");
    assert!(log.contains("\"director\":true"), "{log}");

    let replayed = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--replay-run"),
            tape.as_os_str(),
            OsStr::new("--actions"),
            dir.as_os_str(),
            OsStr::new("--trace"),
            OsStr::new("--json"),
        ],
        "",
    );
    assert!(replayed.status.success(), "stderr: {}", stderr(&replayed));
    assert_eq!(
        stdout(&replayed),
        recorded_trace,
        "the replay is the same trajectory"
    );
    assert!(
        !stderr(&replayed).contains("rt.replay-unused")
            && !stderr(&replayed).contains("rt.replay-orphan"),
        "the replay has no replay notices: {}",
        stderr(&replayed)
    );
}

#[test]
fn a_recorded_director_switch_replays_offset_by_an_interrupt() {
    let dir = scratch("switch-interrupt-replay");
    let image = write_image_named(&dir, "interrupt.csp", INTERRUPTING);
    let spin = write_image_named(&dir, "spin.csp", SPIN);
    write_image_named(&dir, "other.csp", OTHER);
    let trace = dir.join("recorded.tsv");
    let tape = dir.join("run.jsonl");
    let decisions = dir.join("decisions.jsonl");

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("-i"),
        spin.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("20"),
        OsStr::new("--trace-file"),
        trace.as_os_str(),
        OsStr::new("--record"),
        tape.as_os_str(),
        OsStr::new("--decisions"),
        decisions.as_os_str(),
    ]);
    let switched = exchange(
        &mut run,
        "{\"cmd\":\"switch\",\"action\":\"other.csp\",\"instance\":1,\"id\":\"sw\"}\n",
        "the switch response",
    );
    assert_eq!(switched["ok"], true, "{switched}");
    assert_eq!(switched["instance"], 2, "{switched}");
    run.close_stdin();
    let recorded = run.finish();
    assert!(recorded.status.success(), "stderr: {}", stderr(&recorded));

    let recorded_trace = fs::read_to_string(&trace).expect("the trace writes");
    let rows: Vec<&str> = recorded_trace.lines().collect();
    assert_eq!(rows[0], "tick\tbrow_l\tbrow_r", "{recorded_trace}");
    assert!(
        rows.iter().skip(1).any(|row| row.contains("0.9")),
        "the switched action took over: {recorded_trace}"
    );
    let text = fs::read_to_string(&tape).expect("the tape reads");
    let document: Value = serde_json::from_str(&text).expect("the tape is one document");
    let rulings = document["rulings"].as_array().expect("rulings is an array");
    assert_eq!(rulings.len(), 2, "the switch and the interrupt: {text}");
    let directed: Vec<&Value> = rulings
        .iter()
        .filter(|ruling| ruling["director"] == true)
        .collect();
    let arbitrated: Vec<&Value> = rulings
        .iter()
        .filter(|ruling| ruling["director"].is_null())
        .collect();
    assert_eq!(directed.len(), 1, "{text}");
    assert_eq!(arbitrated.len(), 1, "{text}");
    assert_eq!(directed[0]["operations"][0]["load"]["action"], "other.csp");
    assert_eq!(directed[0]["operations"][1]["stop"]["instance"], 1);

    let replay_decisions = dir.join("replay-decisions.jsonl");
    let replayed = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("-i"),
            spin.as_os_str(),
            OsStr::new("--replay-run"),
            tape.as_os_str(),
            OsStr::new("--actions"),
            dir.as_os_str(),
            OsStr::new("--trace"),
            OsStr::new("--json"),
            OsStr::new("--decisions"),
            replay_decisions.as_os_str(),
        ],
        "",
    );
    assert!(replayed.status.success(), "stderr: {}", stderr(&replayed));
    assert_eq!(
        stdout(&replayed),
        recorded_trace,
        "the replay is the same trajectory"
    );
    assert!(
        !stderr(&replayed).contains("rt.replay-unused")
            && !stderr(&replayed).contains("rt.replay-orphan"),
        "the replay has no replay notices: {}",
        stderr(&replayed)
    );
    assert_eq!(
        fs::read_to_string(&replay_decisions).expect("the replayed log reads"),
        fs::read_to_string(&decisions).expect("the recorded log reads"),
        "the replayed ruling stream matches the recording"
    );
}

#[test]
fn param_reloads_an_image_loaded_by_path_without_actions() {
    let dir = scratch("param-path");
    let image = write_image_named(&dir, "act.csp", PARAM);
    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("40"),
    ]);

    let before = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s0\"}\n",
        "the initial state",
    );
    let old = before["state"]["instances"][0]["id"]
        .as_u64()
        .expect("an id");
    assert_eq!(
        before["state"]["instances"][0]["vars"]["i"],
        serde_json::json!([1])
    );

    let response = exchange(
        &mut run,
        "{\"cmd\":\"param\",\"params\":{\"slot\":9},\"id\":\"p\"}\n",
        "the param response",
    );
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["cmd"], "param");
    assert_eq!(response["action"], image.display().to_string());
    let reloaded = response["instance"].as_u64().expect("the new instance id");
    assert_ne!(reloaded, old);

    let state = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s1\"}\n",
        "the state after param",
    );
    let instances = state["state"]["instances"].as_array().expect("instances");
    assert_eq!(instances.len(), 1, "the old instance is gone: {state}");
    assert_eq!(instances[0]["id"], serde_json::json!(reloaded));
    assert_eq!(instances[0]["action"], image.display().to_string());
    assert_eq!(instances[0]["vars"]["i"], serde_json::json!([9]));

    run.close_stdin();
    let output = run.finish();
    assert!(output.status.success(), "stderr: {}", stderr(&output));
}

#[test]
fn two_director_commands_sent_together_land_on_consecutive_ticks() {
    let dir = scratch("two-commands");
    let image = write_image(&dir);
    write_image_named(&dir, "act.csp", PARAM);
    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("40"),
    ]);

    run.send(
        "{\"cmd\":\"switch\",\"action\":\"act.csp\",\"id\":\"sw\"}\n{\"cmd\":\"param\",\"params\":{\"slot\":9},\"id\":\"p\"}\n",
    );
    let first: Value = serde_json::from_str(&run.next_line("the switch response"))
        .expect("the switch response is JSON");
    let second: Value = serde_json::from_str(&run.next_line("the param response"))
        .expect("the param response is JSON");

    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(first["cmd"], "switch", "{first}");
    assert_eq!(second["ok"], true, "{second}");
    assert_eq!(second["cmd"], "param", "{second}");
    let first_tick = first["tick"].as_u64().expect("a tick");
    let second_tick = second["tick"].as_u64().expect("a tick");
    assert_eq!(
        second_tick,
        first_tick + 1,
        "commands apply on consecutive ticks: {first} {second}"
    );
    let switched = first["instance"].as_u64().expect("the new instance id");
    let reloaded = second["instance"].as_u64().expect("the new instance id");
    assert_ne!(reloaded, switched, "{first} {second}");
    assert_eq!(second["action"], "act.csp", "{second}");

    let state = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s\"}\n",
        "the final state",
    );
    let instances = state["state"]["instances"].as_array().expect("instances");
    assert_eq!(instances.len(), 1, "{state}");
    assert_eq!(instances[0]["id"], serde_json::json!(reloaded), "{state}");
    assert_eq!(instances[0]["vars"]["i"], serde_json::json!([9]), "{state}");

    run.close_stdin();
    let output = run.finish();
    assert!(output.status.success(), "stderr: {}", stderr(&output));
}

#[test]
fn a_replay_whose_director_action_cannot_load_reports_it() {
    let dir = scratch("switch-replay-missing-action");
    let image = write_image(&dir);
    write_image_named(&dir, "other.csp", OTHER);
    let tape = dir.join("run.jsonl");
    let decisions = dir.join("decisions.jsonl");

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("20"),
        OsStr::new("--decisions"),
        decisions.as_os_str(),
        OsStr::new("--record"),
        tape.as_os_str(),
    ]);
    let switched = exchange(
        &mut run,
        "{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"sw\"}\n",
        "the switch response",
    );
    assert_eq!(switched["ok"], true, "{switched}");
    run.close_stdin();
    let recorded = run.finish();
    assert!(recorded.status.success(), "stderr: {}", stderr(&recorded));

    let replayed = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--replay-run"),
            tape.as_os_str(),
            OsStr::new("--trace"),
            OsStr::new("--json"),
        ],
        "",
    );
    assert!(replayed.status.success(), "stderr: {}", stderr(&replayed));
    let warning = stderr(&replayed);
    assert!(warning.contains("rt.replay-failed"), "stderr: {warning}");
    assert!(warning.contains("no action directory"), "stderr: {warning}");
    assert!(
        stdout(&replayed).starts_with("tick\tbrow_l\tbrow_r"),
        "stdout: {}",
        stdout(&replayed)
    );
}

#[test]
fn a_recorded_director_param_replays_to_the_same_trace() {
    let dir = scratch("param-replay");
    let image = write_image_named(&dir, "act.csp", PARAM);
    let trace = dir.join("recorded.tsv");
    let tape = dir.join("run.jsonl");
    let decisions = dir.join("decisions.jsonl");

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("20"),
        OsStr::new("--trace-file"),
        trace.as_os_str(),
        OsStr::new("--record"),
        tape.as_os_str(),
        OsStr::new("--decisions"),
        decisions.as_os_str(),
    ]);
    let param = exchange(
        &mut run,
        "{\"cmd\":\"param\",\"params\":{\"slot\":9},\"id\":\"p\"}\n",
        "the param response",
    );
    assert_eq!(param["ok"], true, "{param}");
    assert_eq!(param["action"], image.display().to_string(), "{param}");
    run.close_stdin();
    let recorded = run.finish();
    assert!(recorded.status.success(), "stderr: {}", stderr(&recorded));

    let recorded_trace = fs::read_to_string(&trace).expect("the trace writes");
    let rows: Vec<&str> = recorded_trace.lines().collect();
    assert_eq!(rows[0], "tick\tbrow_l\tbrow_r", "{recorded_trace}");
    assert!(
        rows.last().is_some_and(|row| row.ends_with("\t0.25\t-")),
        "the reloaded image keeps driving: {recorded_trace}"
    );

    let text = fs::read_to_string(&tape).expect("the tape reads");
    let document: Value = serde_json::from_str(&text).expect("the tape is one document");
    let rulings = document["rulings"].as_array().expect("rulings is an array");
    assert_eq!(rulings.len(), 1, "the param is recorded: {text}");
    assert_eq!(rulings[0]["director"], true, "{text}");
    assert_eq!(
        rulings[0]["operations"][0]["load"]["action"],
        image.display().to_string(),
        "{text}"
    );
    assert_eq!(
        rulings[0]["operations"][0]["load"]["params"]["slot"], "9",
        "{text}"
    );
    assert_eq!(rulings[0]["operations"][1]["stop"]["instance"], 0, "{text}");
    assert_ne!(
        rulings[0]["ticket"].as_u64().expect("a ticket") & (1 << 62),
        0,
        "the param kind rides in the ticket: {text}"
    );

    let replayed = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--replay-run"),
            tape.as_os_str(),
            OsStr::new("--trace"),
            OsStr::new("--json"),
        ],
        "",
    );
    assert!(replayed.status.success(), "stderr: {}", stderr(&replayed));
    assert_eq!(
        stdout(&replayed),
        recorded_trace,
        "the replay is the same trajectory"
    );
    let warning = stderr(&replayed);
    assert!(
        !warning.contains("rt.replay-failed")
            && !warning.contains("rt.replay-unused")
            && !warning.contains("rt.replay-orphan"),
        "the replay is clean: {warning}"
    );
}

#[test]
fn a_recorded_director_param_replays_offset_by_an_interrupt() {
    let dir = scratch("param-interrupt-replay");
    let interrupt = write_image_named(&dir, "interrupt.csp", INTERRUPTING);
    let image = write_image_named(&dir, "act.csp", PARAM);
    let trace = dir.join("recorded.tsv");
    let tape = dir.join("run.jsonl");
    let decisions = dir.join("decisions.jsonl");

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        interrupt.as_os_str(),
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("20"),
        OsStr::new("--trace-file"),
        trace.as_os_str(),
        OsStr::new("--record"),
        tape.as_os_str(),
        OsStr::new("--decisions"),
        decisions.as_os_str(),
    ]);
    let param = exchange(
        &mut run,
        "{\"cmd\":\"param\",\"instance\":1,\"params\":{\"slot\":9},\"id\":\"p\"}\n",
        "the param response",
    );
    assert_eq!(param["ok"], true, "{param}");
    assert_eq!(param["instance"], 2, "{param}");
    run.close_stdin();
    let recorded = run.finish();
    assert!(recorded.status.success(), "stderr: {}", stderr(&recorded));

    let recorded_trace = fs::read_to_string(&trace).expect("the trace writes");
    let rows: Vec<&str> = recorded_trace.lines().collect();
    assert_eq!(rows[0], "tick\tbrow_l\tbrow_r", "{recorded_trace}");
    assert!(
        rows.last().is_some_and(|row| row.ends_with("\t0.25\t-")),
        "the param image drives after the interrupt: {recorded_trace}"
    );
    let text = fs::read_to_string(&tape).expect("the tape reads");
    let document: Value = serde_json::from_str(&text).expect("the tape is one document");
    let rulings = document["rulings"].as_array().expect("rulings is an array");
    assert_eq!(rulings.len(), 2, "the param and the interrupt: {text}");
    let directed: Vec<&Value> = rulings
        .iter()
        .filter(|ruling| ruling["director"] == true)
        .collect();
    let arbitrated: Vec<&Value> = rulings
        .iter()
        .filter(|ruling| ruling["director"].is_null())
        .collect();
    assert_eq!(directed.len(), 1, "{text}");
    assert_eq!(arbitrated.len(), 1, "{text}");
    assert_eq!(
        directed[0]["operations"][0]["load"]["action"],
        image.display().to_string(),
        "{text}"
    );
    assert_eq!(
        directed[0]["operations"][0]["load"]["params"]["slot"], "9",
        "{text}"
    );
    assert_eq!(
        directed[0]["operations"][1]["stop"]["instance"], 1,
        "{text}"
    );
    assert_ne!(
        directed[0]["ticket"].as_u64().expect("a ticket") & (1 << 62),
        0,
        "the param kind rides in the ticket: {text}"
    );

    let replay_decisions = dir.join("replay-decisions.jsonl");
    let replayed = run_with_input(
        &[
            OsStr::new("-i"),
            interrupt.as_os_str(),
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--replay-run"),
            tape.as_os_str(),
            OsStr::new("--trace"),
            OsStr::new("--json"),
            OsStr::new("--decisions"),
            replay_decisions.as_os_str(),
        ],
        "",
    );
    assert!(replayed.status.success(), "stderr: {}", stderr(&replayed));
    assert_eq!(
        stdout(&replayed),
        recorded_trace,
        "the replay is the same trajectory"
    );
    let warning = stderr(&replayed);
    assert!(
        !warning.contains("rt.replay-failed")
            && !warning.contains("rt.replay-unused")
            && !warning.contains("rt.replay-orphan"),
        "the replay is clean: {warning}"
    );
    assert_eq!(
        fs::read_to_string(&replay_decisions).expect("the replayed log reads"),
        fs::read_to_string(&decisions).expect("the recorded log reads"),
        "the replayed ruling stream matches the recording"
    );
}

fn failed_command_replays_cleanly(
    dir: &Path,
    name: &str,
    image: &Path,
    actions: Option<&Path>,
    command: &str,
    code: &str,
) {
    let trace = dir.join(format!("{name}.tsv"));
    let tape = dir.join(format!("{name}.jsonl"));
    let decisions = dir.join(format!("{name}-decisions.jsonl"));
    let mut args: Vec<&OsStr> = vec![OsStr::new("-i"), image.as_os_str()];
    if let Some(actions) = actions {
        args.push(OsStr::new("--actions"));
        args.push(actions.as_os_str());
    }
    args.extend([
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("30"),
        OsStr::new("--trace-file"),
        trace.as_os_str(),
        OsStr::new("--record"),
        tape.as_os_str(),
        OsStr::new("--decisions"),
        decisions.as_os_str(),
    ]);
    let mut run = Interactive::spawn(&args);
    let response = exchange(&mut run, command, "the failed director response");
    assert_eq!(response["ok"], false, "{name}: {response}");
    assert_eq!(response["error"]["code"], code, "{name}: {response}");
    run.close_stdin();
    let recorded = run.finish();
    assert!(
        recorded.status.success(),
        "{name}: stderr: {}",
        stderr(&recorded)
    );

    let recorded_trace = fs::read_to_string(&trace).expect("the trace writes");
    assert!(
        recorded_trace
            .lines()
            .skip(1)
            .any(|row| row.split('\t').nth(1) == Some("-")),
        "{name}: the target stopped: {recorded_trace}"
    );
    let text = fs::read_to_string(&tape).expect("the tape reads");
    let document: Value = serde_json::from_str(&text).expect("the tape is one document");
    let rulings = document["rulings"].as_array().expect("rulings is an array");
    assert_eq!(
        rulings.len(),
        1,
        "{name}: only the applied stop is recorded: {text}"
    );
    assert_eq!(rulings[0]["director"], true, "{name}: {text}");
    assert_eq!(
        rulings[0]["operations"].as_array().map(Vec::len),
        Some(1),
        "{name}: {text}"
    );
    assert!(
        rulings[0]["operations"][0]["stop"].is_object(),
        "{name}: {text}"
    );

    let replayed = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--replay-run"),
            tape.as_os_str(),
            OsStr::new("--trace"),
            OsStr::new("--json"),
        ],
        "",
    );
    assert!(
        replayed.status.success(),
        "{name}: stderr: {}",
        stderr(&replayed)
    );
    assert_eq!(
        stdout(&replayed),
        recorded_trace,
        "{name}: the replay is the same trajectory"
    );
    let warning = stderr(&replayed);
    assert!(
        !warning.contains("rt.replay-failed")
            && !warning.contains("rt.replay-unused")
            && !warning.contains("rt.replay-orphan"),
        "{name}: the replay is clean: {warning}"
    );
}

#[test]
fn failed_director_commands_record_cleanly_and_replay_to_the_same_trace() {
    let dir = scratch("failed-command-replay");
    let image = write_image_named(&dir, "act.csp", PARAM);

    failed_command_replays_cleanly(
        &dir,
        "switch-no-actions",
        &image,
        None,
        "{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"sw\"}\n",
        "rt.director-no-actions",
    );
    failed_command_replays_cleanly(
        &dir,
        "switch-unknown-action",
        &image,
        Some(&dir),
        "{\"cmd\":\"switch\",\"action\":\"absent.csp\",\"id\":\"sw\"}\n",
        "rt.director-unknown-action",
    );
    failed_command_replays_cleanly(
        &dir,
        "param-load-failure",
        &image,
        None,
        "{\"cmd\":\"param\",\"params\":{\"slot\":\"sword\"},\"id\":\"p\"}\n",
        "rt.director-load-failed",
    );
}

#[test]
fn a_replay_run_with_the_director_refuses_live_switch_and_param() {
    let dir = scratch("replay-run-director");
    let image = write_image(&dir);
    write_image_named(&dir, "other.csp", OTHER);
    let tape = dir.join("run.jsonl");
    let decisions = dir.join("decisions.jsonl");

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("20"),
        OsStr::new("--record"),
        tape.as_os_str(),
        OsStr::new("--decisions"),
        decisions.as_os_str(),
    ]);
    let switched = exchange(
        &mut run,
        "{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"sw\"}\n",
        "the switch response",
    );
    assert_eq!(switched["ok"], true, "{switched}");
    run.close_stdin();
    let recorded = run.finish();
    assert!(recorded.status.success(), "stderr: {}", stderr(&recorded));

    let baseline_trace = dir.join("baseline.tsv");
    let baseline = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--replay-run"),
            tape.as_os_str(),
            OsStr::new("--actions"),
            dir.as_os_str(),
            OsStr::new("--trace-file"),
            baseline_trace.as_os_str(),
            OsStr::new("--json"),
        ],
        "",
    );
    assert!(baseline.status.success(), "stderr: {}", stderr(&baseline));

    let with_trace = dir.join("with-director.tsv");
    let with_director = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--replay-run"),
            tape.as_os_str(),
            OsStr::new("--actions"),
            dir.as_os_str(),
            OsStr::new("--director"),
            OsStr::new("--trace-file"),
            with_trace.as_os_str(),
            OsStr::new("--json"),
        ],
        "{\"cmd\":\"state\",\"id\":\"s\"}\n{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"sw2\"}\n{\"cmd\":\"param\",\"params\":{\"slot\":9},\"id\":\"p\"}\n",
    );
    assert!(
        with_director.status.success(),
        "stderr: {}",
        stderr(&with_director)
    );
    let lines = director_lines(&with_director);
    assert_eq!(lines.len(), 3, "stdout: {}", stdout(&with_director));

    assert_eq!(lines[0]["ok"], true, "{}", lines[0]);
    assert_eq!(lines[0]["cmd"], "state", "{}", lines[0]);
    assert_eq!(lines[0]["id"], "s", "{}", lines[0]);
    assert!(lines[0]["tick"].is_u64(), "{}", lines[0]);

    for (index, (cmd, id)) in [("switch", "sw2"), ("param", "p")].into_iter().enumerate() {
        let failure = &lines[index + 1];
        assert_eq!(failure["ok"], false, "{failure}");
        assert_eq!(failure["cmd"], cmd, "{failure}");
        assert_eq!(failure["id"], id, "{failure}");
        assert!(failure["tick"].is_u64(), "{failure}");
        assert_eq!(
            failure["error"]["code"], "rt.director-replaying",
            "{failure}"
        );
        let message = failure["error"]["message"].as_str().expect("a message");
        assert!(
            message.contains("replaying") && message.contains(cmd),
            "{failure}"
        );
    }

    assert_eq!(
        fs::read_to_string(&with_trace).expect("the replay trace writes"),
        fs::read_to_string(&baseline_trace).expect("the baseline trace writes"),
        "the replay is the same trajectory with the director attached"
    );
    assert_eq!(
        stderr(&with_director),
        stderr(&baseline),
        "the replay diagnostics match"
    );
}

#[test]
fn a_decision_log_replay_with_the_director_refuses_live_switch_and_param() {
    let dir = scratch("replay-director");
    let image = write_image(&dir);
    write_image_named(&dir, "other.csp", OTHER);
    let decisions = dir.join("decisions.jsonl");

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("20"),
        OsStr::new("--decisions"),
        decisions.as_os_str(),
    ]);
    let switched = exchange(
        &mut run,
        "{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"sw\"}\n",
        "the switch response",
    );
    assert_eq!(switched["ok"], true, "{switched}");
    run.close_stdin();
    let recorded = run.finish();
    assert!(recorded.status.success(), "stderr: {}", stderr(&recorded));

    let baseline_trace = dir.join("baseline.tsv");
    let baseline = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--actions"),
            dir.as_os_str(),
            OsStr::new("--replay"),
            decisions.as_os_str(),
            OsStr::new("--ticks"),
            OsStr::new("20"),
            OsStr::new("--trace-file"),
            baseline_trace.as_os_str(),
            OsStr::new("--json"),
        ],
        "",
    );
    assert!(baseline.status.success(), "stderr: {}", stderr(&baseline));

    let with_trace = dir.join("with-director.tsv");
    let mut replay = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--replay"),
        decisions.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("20"),
        OsStr::new("--trace-file"),
        with_trace.as_os_str(),
        OsStr::new("--json"),
    ]);
    replay.send(
        "{\"cmd\":\"state\",\"id\":\"s\"}\n{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"sw2\"}\n{\"cmd\":\"param\",\"params\":{\"slot\":9},\"id\":\"p\"}\n",
    );
    let lines: Vec<Value> = (0..3)
        .map(|_| {
            let line = replay.next_line("the replay director response");
            let value: Value = serde_json::from_str(&line).expect("the response is JSON");
            assert_eq!(value["kind"], "director", "line: {line}");
            value
        })
        .collect();
    replay.close_stdin();
    let with_director = replay.finish();
    assert!(
        with_director.status.success(),
        "stderr: {}",
        stderr(&with_director)
    );

    assert_eq!(lines[0]["ok"], true, "{}", lines[0]);
    assert_eq!(lines[0]["cmd"], "state", "{}", lines[0]);
    assert_eq!(lines[0]["id"], "s", "{}", lines[0]);
    assert!(lines[0]["tick"].is_u64(), "{}", lines[0]);

    for (index, (cmd, id)) in [("switch", "sw2"), ("param", "p")].into_iter().enumerate() {
        let failure = &lines[index + 1];
        assert_eq!(failure["ok"], false, "{failure}");
        assert_eq!(failure["cmd"], cmd, "{failure}");
        assert_eq!(failure["id"], id, "{failure}");
        assert!(failure["tick"].is_u64(), "{failure}");
        assert_eq!(
            failure["error"]["code"], "rt.director-replaying",
            "{failure}"
        );
        let message = failure["error"]["message"].as_str().expect("a message");
        assert!(
            message.contains("replaying") && message.contains(cmd),
            "{failure}"
        );
    }

    assert_eq!(
        fs::read_to_string(&with_trace).expect("the replay trace writes"),
        fs::read_to_string(&baseline_trace).expect("the baseline trace writes"),
        "the replayed trajectory is unchanged by the attached director"
    );
    assert_eq!(
        stderr(&with_director),
        stderr(&baseline),
        "the replay diagnostics match"
    );
}

const HALT: &str = "\
.layer 10
.clock hz = 50
.fuel 4096
.max_wait 600.0

.text
    HALT
";

#[test]
fn pause_freezes_the_tick_and_matches_an_unpaused_prefix() {
    let dir = scratch("pause-prefix");
    let image = write_image(&dir);
    let trace = dir.join("paused.tsv");

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("20"),
        OsStr::new("--trace-file"),
        trace.as_os_str(),
    ]);

    let pause = exchange(
        &mut run,
        "{\"cmd\":\"pause\",\"id\":\"p\"}\n",
        "the pause response",
    );
    assert_eq!(pause["ok"], true, "{pause}");
    assert_eq!(pause["cmd"], "pause", "{pause}");
    assert_eq!(pause["id"], "p", "{pause}");
    assert_eq!(pause["paused"], true, "{pause}");
    let tick = pause["tick"].as_u64().expect("a tick");

    let state = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s1\"}\n",
        "the paused state",
    );
    assert_eq!(state["ok"], true, "{state}");
    assert_eq!(state["tick"], tick, "{state}");
    assert_eq!(state["state"]["tick"], tick, "{state}");
    assert_eq!(state["state"]["paused"], true, "{state}");
    assert_eq!(state["state"]["ended"], false, "{state}");
    assert!(state["state"]["outcome"].is_null(), "{state}");

    let frozen = fs::read(&trace).expect("the trace reads");
    let baseline_trace = dir.join("prefix.tsv");
    let tick_arg = tick.to_string();
    let baseline = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--ticks"),
            OsStr::new(&tick_arg),
            OsStr::new("--unpaced"),
            OsStr::new("--trace-file"),
            baseline_trace.as_os_str(),
        ],
        "",
    );
    assert!(baseline.status.success(), "stderr: {}", stderr(&baseline));
    assert_eq!(
        frozen,
        fs::read(&baseline_trace).expect("the baseline trace reads"),
        "the paused prefix is the same trajectory"
    );

    thread::sleep(Duration::from_millis(120));
    let later = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s2\"}\n",
        "the state after waiting while paused",
    );
    assert_eq!(later["tick"], tick, "{later}");
    assert_eq!(later["state"]["paused"], true, "{later}");
    assert_eq!(
        fs::read(&trace).expect("the trace still reads"),
        frozen,
        "no trace row is written while paused"
    );

    let resumed = exchange(
        &mut run,
        "{\"cmd\":\"resume\",\"id\":\"r\"}\n",
        "the resume response",
    );
    assert_eq!(resumed["ok"], true, "{resumed}");
    assert_eq!(resumed["paused"], false, "{resumed}");
    run.close_stdin();
    let output = run.finish();
    assert!(output.status.success(), "stderr: {}", stderr(&output));
}

#[test]
fn resume_after_a_real_pause_keeps_the_trace_without_catch_up() {
    let dir = scratch("pause-resume");
    let image = write_image(&dir);
    let trace = dir.join("recorded.tsv");

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("10"),
        OsStr::new("--trace-file"),
        trace.as_os_str(),
    ]);

    let pause = exchange(
        &mut run,
        "{\"cmd\":\"pause\",\"id\":\"p\"}\n",
        "the pause response",
    );
    assert_eq!(pause["ok"], true, "{pause}");
    assert_eq!(pause["paused"], true, "{pause}");
    let paused_tick = pause["tick"].as_u64().expect("a tick");
    assert!(paused_tick < 5, "the pause lands early: {paused_tick}");

    thread::sleep(Duration::from_millis(400));
    let resumed_at = Instant::now();
    let resumed = exchange(
        &mut run,
        "{\"cmd\":\"resume\",\"id\":\"r\"}\n",
        "the resume response",
    );
    assert_eq!(resumed["ok"], true, "{resumed}");
    assert_eq!(resumed["paused"], false, "{resumed}");
    assert_eq!(
        resumed["tick"], paused_tick,
        "resume does not tick: {resumed}"
    );
    run.close_stdin();
    let output = run.finish();
    let resumed_for = resumed_at.elapsed();
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    let remaining = 10 - paused_tick;
    assert!(
        resumed_for >= Duration::from_millis(remaining * 10),
        "the remaining {remaining} ticks were paced, not caught up: {resumed_for:?}"
    );

    let baseline_trace = dir.join("baseline.tsv");
    let baseline = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--ticks"),
            OsStr::new("10"),
            OsStr::new("--unpaced"),
            OsStr::new("--trace-file"),
            baseline_trace.as_os_str(),
        ],
        "",
    );
    assert!(baseline.status.success(), "stderr: {}", stderr(&baseline));
    assert_eq!(
        fs::read(&trace).expect("the trace reads"),
        fs::read(&baseline_trace).expect("the baseline trace reads"),
        "the resumed run is the same trajectory"
    );
}

#[test]
fn resume_in_an_endless_run_does_not_catch_up_the_pause() {
    let dir = scratch("pause-endless");
    let image = write_image_named(&dir, "spin.csp", SPIN);

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--director"),
    ]);
    let pause = exchange(
        &mut run,
        "{\"cmd\":\"pause\",\"id\":\"p\"}\n",
        "the pause response",
    );
    assert_eq!(pause["ok"], true, "{pause}");
    let paused_tick = pause["tick"].as_u64().expect("a tick");

    thread::sleep(Duration::from_millis(400));
    let resumed_at = Instant::now();
    let resumed = exchange(
        &mut run,
        "{\"cmd\":\"resume\",\"id\":\"r\"}\n",
        "the resume response",
    );
    assert_eq!(resumed["ok"], true, "{resumed}");
    assert_eq!(resumed["tick"], paused_tick, "{resumed}");

    loop {
        let state = exchange(
            &mut run,
            "{\"cmd\":\"state\",\"id\":\"s\"}\n",
            "the resumed state",
        );
        let tick = state["state"]["tick"].as_u64().expect("a tick");
        if tick >= paused_tick + 5 {
            break;
        }
        assert!(
            resumed_at.elapsed() < Duration::from_secs(5),
            "the endless run did not advance: {state}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        resumed_at.elapsed() >= Duration::from_millis(60),
        "five ticks were paced, not caught up: {:?}",
        resumed_at.elapsed()
    );

    interrupt(&run.child);
    let output = run.finish();
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
}

#[test]
fn a_switch_sent_while_paused_waits_for_the_first_resumed_tick() {
    let dir = scratch("pause-switch");
    let image = write_image(&dir);
    write_image_named(&dir, "other.csp", OTHER);
    let trace = dir.join("paused.tsv");

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("12"),
        OsStr::new("--trace-file"),
        trace.as_os_str(),
    ]);

    let pause = exchange(
        &mut run,
        "{\"cmd\":\"pause\",\"id\":\"p\"}\n",
        "the pause response",
    );
    assert_eq!(pause["ok"], true, "{pause}");
    let paused_tick = pause["tick"].as_u64().expect("a tick");
    assert!(paused_tick < 5, "the pause lands early: {paused_tick}");

    run.send("{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"sw\"}\n");
    let state = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s1\"}\n",
        "the paused state",
    );
    assert_eq!(state["ok"], true, "{state}");
    assert_eq!(state["cmd"], "state", "{state}");
    assert_eq!(state["state"]["paused"], true, "{state}");
    assert_eq!(state["state"]["tick"], paused_tick, "{state}");
    let instances = state["state"]["instances"].as_array().expect("instances");
    assert_eq!(instances.len(), 1, "the switch is still queued: {state}");
    assert_eq!(instances[0]["id"], 0, "{state}");
    assert_eq!(
        instances[0]["action"],
        image.display().to_string(),
        "{state}"
    );
    assert!(
        !run.seen
            .iter()
            .any(|line| line.contains("\"cmd\":\"switch\"")),
        "no switch response while paused: {:?}",
        run.seen
    );

    let resumed = exchange(
        &mut run,
        "{\"cmd\":\"resume\",\"id\":\"r\"}\n",
        "the resume response",
    );
    assert_eq!(resumed["ok"], true, "{resumed}");
    assert_eq!(resumed["paused"], false, "{resumed}");
    assert_eq!(resumed["tick"], paused_tick, "{resumed}");

    let switched: Value = serde_json::from_str(&run.next_line("the switch response"))
        .expect("the switch response is JSON");
    assert_eq!(switched["ok"], true, "{switched}");
    assert_eq!(switched["cmd"], "switch", "{switched}");
    assert_eq!(switched["id"], "sw", "{switched}");
    assert_eq!(switched["action"], "other.csp", "{switched}");
    let switched_tick = switched["tick"].as_u64().expect("a tick");
    assert_eq!(
        switched_tick,
        paused_tick + 1,
        "the first tick after resume applied it: {switched}"
    );
    let new_id = switched["instance"].as_u64().expect("the new instance id");
    assert_ne!(new_id, 0, "{switched}");

    run.close_stdin();
    let output = run.finish();
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    let source_baseline = dir.join("source.tsv");
    let source = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--ticks"),
            OsStr::new("12"),
            OsStr::new("--unpaced"),
            OsStr::new("--trace-file"),
            source_baseline.as_os_str(),
        ],
        "",
    );
    assert!(source.status.success(), "stderr: {}", stderr(&source));
    let other_baseline = dir.join("other.tsv");
    let other_image = dir.join("other.csp");
    let other = run_with_input(
        &[
            OsStr::new("-i"),
            other_image.as_os_str(),
            OsStr::new("--ticks"),
            OsStr::new("12"),
            OsStr::new("--unpaced"),
            OsStr::new("--trace-file"),
            other_baseline.as_os_str(),
        ],
        "",
    );
    assert!(other.status.success(), "stderr: {}", stderr(&other));

    let rows: Vec<String> = fs::read_to_string(&trace)
        .expect("the trace reads")
        .lines()
        .map(str::to_owned)
        .collect();
    let source_rows: Vec<String> = fs::read_to_string(&source_baseline)
        .expect("the source baseline reads")
        .lines()
        .map(str::to_owned)
        .collect();
    let other_rows: Vec<String> = fs::read_to_string(&other_baseline)
        .expect("the other baseline reads")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(rows.len(), 13, "the trace covers 12 ticks: {rows:?}");
    assert_eq!(rows[0], source_rows[0], "header");
    for tick in 0..12u64 {
        let index = tick as usize + 1;
        let expected = if tick < switched_tick {
            &source_rows[index]
        } else {
            &other_rows[index]
        };
        assert_eq!(&rows[index], expected, "tick {tick}: {rows:?}");
    }
}

#[test]
fn pause_and_resume_are_idempotent() {
    let dir = scratch("pause-idempotent");
    let image = write_image(&dir);

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("40"),
    ]);

    let idle_resume = exchange(
        &mut run,
        "{\"cmd\":\"resume\",\"id\":\"r0\"}\n",
        "the idle resume response",
    );
    assert_eq!(idle_resume["ok"], true, "{idle_resume}");
    assert_eq!(idle_resume["cmd"], "resume", "{idle_resume}");
    assert_eq!(idle_resume["id"], "r0", "{idle_resume}");
    assert_eq!(idle_resume["paused"], false, "{idle_resume}");

    let paused = exchange(
        &mut run,
        "{\"cmd\":\"pause\",\"id\":\"p1\"}\n",
        "the pause response",
    );
    assert_eq!(paused["ok"], true, "{paused}");
    assert_eq!(paused["paused"], true, "{paused}");

    let paused_again = exchange(
        &mut run,
        "{\"cmd\":\"pause\",\"id\":\"p2\"}\n",
        "the repeated pause response",
    );
    assert_eq!(paused_again["ok"], true, "{paused_again}");
    assert_eq!(paused_again["paused"], true, "{paused_again}");
    assert_eq!(paused_again["tick"], paused["tick"], "{paused_again}");

    let state = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s\"}\n",
        "the paused state",
    );
    assert_eq!(state["state"]["paused"], true, "{state}");

    let resumed = exchange(
        &mut run,
        "{\"cmd\":\"resume\",\"id\":\"r1\"}\n",
        "the resume response",
    );
    assert_eq!(resumed["ok"], true, "{resumed}");
    assert_eq!(resumed["paused"], false, "{resumed}");

    let resumed_again = exchange(
        &mut run,
        "{\"cmd\":\"resume\",\"id\":\"r2\"}\n",
        "the repeated resume response",
    );
    assert_eq!(resumed_again["ok"], true, "{resumed_again}");
    assert_eq!(resumed_again["paused"], false, "{resumed_again}");

    run.close_stdin();
    let output = run.finish();
    assert!(output.status.success(), "stderr: {}", stderr(&output));
}

#[test]
fn pause_and_resume_after_the_run_ends_are_unapplied() {
    let dir = scratch("pause-unapplied-end");
    let image = write_image(&dir);

    let output = run_director(
        &image,
        "0",
        "{\"cmd\":\"pause\",\"id\":\"p\"}\n{\"cmd\":\"resume\",\"id\":\"r\"}\n{\"cmd\":\"state\",\"id\":\"s\"}\n",
    );

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let lines = director_lines(&output);
    assert_eq!(lines.len(), 3, "stdout: {}", stdout(&output));
    for (line, (cmd, id)) in lines[..2].iter().zip([("pause", "p"), ("resume", "r")]) {
        assert_eq!(line["ok"], false, "{line}");
        assert_eq!(line["cmd"], cmd, "{line}");
        assert_eq!(line["id"], id, "{line}");
        assert_eq!(line["tick"], 0, "{line}");
        assert_eq!(line["error"]["code"], "rt.director-unapplied", "{line}");
    }
    let state = &lines[2];
    assert_eq!(state["ok"], true, "{state}");
    assert_eq!(state["state"]["paused"], false, "{state}");
    assert_eq!(state["state"]["ended"], true, "{state}");
    assert_eq!(state["state"]["outcome"], "budget", "{state}");
    assert_eq!(state["state"]["tick"], 0, "{state}");
}

#[test]
fn queued_rulings_are_unapplied_when_the_run_ends_paused() {
    let dir = scratch("paused-unapplied");
    let image = write_image_named(&dir, "spin.csp", SPIN);
    write_image_named(&dir, "act.csp", PARAM);

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("100"),
    ]);

    let pause = exchange(
        &mut run,
        "{\"cmd\":\"pause\",\"id\":\"p\"}\n",
        "the pause response",
    );
    assert_eq!(pause["ok"], true, "{pause}");
    assert_eq!(pause["paused"], true, "{pause}");

    run.send(
        "{\"cmd\":\"switch\",\"action\":\"act.csp\",\"id\":\"sw\"}\n{\"cmd\":\"param\",\"params\":{\"slot\":9},\"id\":\"r\"}\n",
    );
    let state = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s\"}\n",
        "the paused state",
    );
    assert_eq!(state["state"]["paused"], true, "{state}");
    assert!(
        !run.seen
            .iter()
            .any(|line| line.contains("\"cmd\":\"switch\"") || line.contains("\"cmd\":\"param\"")),
        "no ruling response while paused: {:?}",
        run.seen
    );

    interrupt(&run.child);
    let output = run.finish();
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let lines = director_lines(&output);
    let unapplied: Vec<&Value> = lines
        .iter()
        .filter(|line| line["cmd"] == "switch" || line["cmd"] == "param")
        .collect();
    assert_eq!(unapplied.len(), 2, "stdout: {}", stdout(&output));
    for (line, (cmd, id)) in unapplied.iter().zip([("switch", "sw"), ("param", "r")]) {
        assert_eq!(line["ok"], false, "{line}");
        assert_eq!(line["cmd"], cmd, "{line}");
        assert_eq!(line["id"], id, "{line}");
        assert_eq!(line["error"]["code"], "rt.director-unapplied", "{line}");
    }
    assert!(
        !stdout(&output).contains("rt.director-unpaired-outcome"),
        "stdout: {}",
        stdout(&output)
    );
}

#[test]
fn state_reports_pause_and_terminal_outcome() {
    let dir = scratch("state-fields");
    let image = write_image(&dir);

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("40"),
    ]);
    let running = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s0\"}\n",
        "the running state",
    );
    assert_eq!(running["state"]["paused"], false, "{running}");
    assert_eq!(running["state"]["ended"], false, "{running}");
    assert!(running["state"]["outcome"].is_null(), "{running}");

    let paused = exchange(
        &mut run,
        "{\"cmd\":\"pause\",\"id\":\"p\"}\n",
        "the pause response",
    );
    assert_eq!(paused["ok"], true, "{paused}");
    let paused_state = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s1\"}\n",
        "the paused state",
    );
    assert_eq!(paused_state["state"]["paused"], true, "{paused_state}");
    assert_eq!(paused_state["state"]["ended"], false, "{paused_state}");
    assert!(paused_state["state"]["outcome"].is_null(), "{paused_state}");

    let resumed = exchange(
        &mut run,
        "{\"cmd\":\"resume\",\"id\":\"r\"}\n",
        "the resume response",
    );
    assert_eq!(resumed["ok"], true, "{resumed}");
    run.close_stdin();
    let stopped = run.finish();
    assert!(stopped.status.success(), "stderr: {}", stderr(&stopped));

    let mut budget = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("1"),
        OsStr::new("--unpaced"),
    ]);
    thread::sleep(Duration::from_millis(200));
    let ended = exchange(
        &mut budget,
        "{\"cmd\":\"state\",\"id\":\"end\"}\n",
        "the budget-ended state",
    );
    assert_eq!(ended["ok"], true, "{ended}");
    assert_eq!(ended["state"]["paused"], false, "{ended}");
    assert_eq!(ended["state"]["ended"], true, "{ended}");
    assert_eq!(ended["state"]["outcome"], "budget", "{ended}");
    assert_eq!(ended["tick"], 1, "{ended}");
    budget.close_stdin();
    let budget_output = budget.finish();
    assert!(
        budget_output.status.success(),
        "stderr: {}",
        stderr(&budget_output)
    );

    let halt = write_image_named(&dir, "halt.csp", HALT);
    let mut halted = Interactive::spawn(&[
        OsStr::new("-i"),
        halt.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--until-halt"),
    ]);
    thread::sleep(Duration::from_millis(200));
    let halted_state = exchange(
        &mut halted,
        "{\"cmd\":\"state\",\"id\":\"halt\"}\n",
        "the halted state",
    );
    assert_eq!(halted_state["ok"], true, "{halted_state}");
    assert_eq!(halted_state["state"]["ended"], true, "{halted_state}");
    assert_eq!(halted_state["state"]["outcome"], "halted", "{halted_state}");
    halted.close_stdin();
    let halted_output = halted.finish();
    assert!(
        halted_output.status.success(),
        "stderr: {}",
        stderr(&halted_output)
    );
}

#[test]
fn a_paused_run_with_a_queued_switch_records_and_replays_exactly() {
    let dir = scratch("pause-record-replay");
    let image = write_image(&dir);
    write_image_named(&dir, "other.csp", OTHER);
    let trace = dir.join("recorded.tsv");
    let tape = dir.join("run.jsonl");
    let decisions = dir.join("decisions.jsonl");

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("20"),
        OsStr::new("--trace-file"),
        trace.as_os_str(),
        OsStr::new("--record"),
        tape.as_os_str(),
        OsStr::new("--decisions"),
        decisions.as_os_str(),
    ]);
    let pause = exchange(
        &mut run,
        "{\"cmd\":\"pause\",\"id\":\"p\"}\n",
        "the pause response",
    );
    assert_eq!(pause["ok"], true, "{pause}");
    let paused_tick = pause["tick"].as_u64().expect("a tick");

    run.send("{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"sw\"}\n");
    let state = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s\"}\n",
        "the paused state",
    );
    assert_eq!(state["state"]["paused"], true, "{state}");
    assert_eq!(state["state"]["tick"], paused_tick, "{state}");
    let instances = state["state"]["instances"].as_array().expect("instances");
    assert_eq!(instances.len(), 1, "{state}");
    assert_eq!(instances[0]["id"], 0, "{state}");
    assert_eq!(
        instances[0]["action"],
        image.display().to_string(),
        "{state}"
    );

    thread::sleep(Duration::from_millis(80));
    let resumed = exchange(
        &mut run,
        "{\"cmd\":\"resume\",\"id\":\"r\"}\n",
        "the resume response",
    );
    assert_eq!(resumed["ok"], true, "{resumed}");
    assert_eq!(resumed["paused"], false, "{resumed}");
    let switched: Value = serde_json::from_str(&run.next_line("the switch response"))
        .expect("the switch response is JSON");
    assert_eq!(switched["ok"], true, "{switched}");
    assert_eq!(switched["tick"], paused_tick + 1, "{switched}");

    run.close_stdin();
    let recorded = run.finish();
    assert!(recorded.status.success(), "stderr: {}", stderr(&recorded));

    let recorded_trace = fs::read_to_string(&trace).expect("the trace writes");
    let text = fs::read_to_string(&tape).expect("the tape reads");
    let document: Value = serde_json::from_str(&text).expect("the tape is one document");
    let rulings = document["rulings"].as_array().expect("rulings is an array");
    assert_eq!(rulings.len(), 1, "the switch is recorded: {text}");
    assert_eq!(rulings[0]["director"], true, "{text}");
    let log = fs::read_to_string(&decisions).expect("the decisions log reads");
    assert!(log.contains("\"kind\":\"ruling\""), "{log}");

    let replayed = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--replay-run"),
            tape.as_os_str(),
            OsStr::new("--actions"),
            dir.as_os_str(),
            OsStr::new("--trace"),
            OsStr::new("--json"),
        ],
        "",
    );
    assert!(replayed.status.success(), "stderr: {}", stderr(&replayed));
    assert_eq!(
        stdout(&replayed),
        recorded_trace,
        "the replay is the same trajectory"
    );
    let warning = stderr(&replayed);
    assert!(
        !warning.contains("rt.replay-failed")
            && !warning.contains("rt.replay-unused")
            && !warning.contains("rt.replay-orphan"),
        "the replay is clean: {warning}"
    );
}

#[test]
fn a_replay_run_allows_pause_and_resume_but_refuses_live_rulings() {
    let dir = scratch("replay-run-pause");
    let image = write_image(&dir);
    let tape = dir.join("run.jsonl");
    let recorded = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--ticks"),
            OsStr::new("20000"),
            OsStr::new("--unpaced"),
            OsStr::new("--record"),
            tape.as_os_str(),
        ],
        "",
    );
    assert!(recorded.status.success(), "stderr: {}", stderr(&recorded));

    let baseline_trace = dir.join("baseline.tsv");
    let baseline = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--replay-run"),
            tape.as_os_str(),
            OsStr::new("--trace-file"),
            baseline_trace.as_os_str(),
            OsStr::new("--json"),
        ],
        "",
    );
    assert!(baseline.status.success(), "stderr: {}", stderr(&baseline));

    let replay_trace = dir.join("replay.tsv");
    let mut replay = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--replay-run"),
        tape.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--trace-file"),
        replay_trace.as_os_str(),
        OsStr::new("--json"),
    ]);
    let pause = exchange(
        &mut replay,
        "{\"cmd\":\"pause\",\"id\":\"p\"}\n",
        "the replay pause response",
    );
    assert_eq!(pause["ok"], true, "{pause}");
    assert_eq!(pause["cmd"], "pause", "{pause}");
    assert_eq!(pause["paused"], true, "{pause}");
    let paused_tick = pause["tick"].as_u64().expect("a tick");

    let paused_state = exchange(
        &mut replay,
        "{\"cmd\":\"state\",\"id\":\"s1\"}\n",
        "the paused replay state",
    );
    assert_eq!(paused_state["state"]["paused"], true, "{paused_state}");
    assert_eq!(paused_state["state"]["tick"], paused_tick, "{paused_state}");

    thread::sleep(Duration::from_millis(80));
    let later_state = exchange(
        &mut replay,
        "{\"cmd\":\"state\",\"id\":\"s2\"}\n",
        "the state after waiting while paused",
    );
    assert_eq!(later_state["state"]["tick"], paused_tick, "{later_state}");

    for (cmd, id, command) in [
        (
            "switch",
            "sw",
            "{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"sw\"}\n",
        ),
        (
            "param",
            "pm",
            "{\"cmd\":\"param\",\"params\":{\"slot\":9},\"id\":\"pm\"}\n",
        ),
    ] {
        let failure = exchange(&mut replay, command, "the replay refusal");
        assert_eq!(failure["ok"], false, "{failure}");
        assert_eq!(failure["cmd"], cmd, "{failure}");
        assert_eq!(failure["id"], id, "{failure}");
        assert_eq!(
            failure["error"]["code"], "rt.director-replaying",
            "{failure}"
        );
    }

    let resumed = exchange(
        &mut replay,
        "{\"cmd\":\"resume\",\"id\":\"r\"}\n",
        "the replay resume response",
    );
    assert_eq!(resumed["ok"], true, "{resumed}");
    assert_eq!(resumed["paused"], false, "{resumed}");
    assert_eq!(resumed["tick"], paused_tick, "{resumed}");

    replay.close_stdin();
    let output = replay.finish();
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(
        fs::read(&replay_trace).expect("the replay trace reads"),
        fs::read(&baseline_trace).expect("the baseline trace reads"),
        "the replayed trajectory is unchanged by pause and resume"
    );
}

/// The run report is written alongside the director lines on stdout when
/// --report json is passed; this parses both without assuming only one kind.
fn mixed_lines(output: &Output) -> Vec<Value> {
    stdout(output)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("non-JSON line: {line}")))
        .collect()
}

fn assert_paused_eof_stops(output: &Output, paused_tick: Option<u64>) {
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(output));
    let lines = mixed_lines(output);
    let unapplied: Vec<&Value> = lines
        .iter()
        .filter(|line| line["cmd"] == "switch" || line["cmd"] == "param")
        .collect();
    assert_eq!(unapplied.len(), 2, "stdout: {}", stdout(output));
    for (line, (cmd, id)) in unapplied.iter().zip([("switch", "sw"), ("param", "pm")]) {
        assert_eq!(line["ok"], false, "{line}");
        assert_eq!(line["cmd"], cmd, "{line}");
        assert_eq!(line["id"], id, "{line}");
        assert_eq!(line["error"]["code"], "rt.director-unapplied", "{line}");
        if let Some(tick) = paused_tick {
            assert_eq!(line["tick"], tick, "{line}");
        }
    }
    let report = lines
        .iter()
        .find(|line| line["kind"] == "run")
        .expect("the run report is written");
    assert_eq!(report["outcome"], "stopped", "{report}");
    if let Some(tick) = paused_tick {
        assert_eq!(report["ticks"], tick, "{report}");
    }

    let warning = stderr(output);
    assert!(
        warning.contains("warning[rt.director-paused-eof]"),
        "stderr: {warning}"
    );
    assert!(
        warning.contains("stdin") && warning.contains("paused"),
        "stderr: {warning}"
    );
}

#[test]
fn closing_stdin_while_paused_stops_the_run_and_reports_it() {
    let dir = scratch("pause-eof");
    let image = write_image(&dir);
    write_image_named(&dir, "other.csp", OTHER);

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("100"),
        OsStr::new("--report"),
        OsStr::new("json"),
    ]);
    let pause = exchange(
        &mut run,
        "{\"cmd\":\"pause\",\"id\":\"p\"}\n",
        "the pause response",
    );
    assert_eq!(pause["ok"], true, "{pause}");
    assert_eq!(pause["paused"], true, "{pause}");
    let paused_tick = pause["tick"].as_u64().expect("a tick");

    run.send(
        "{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"sw\"}\n{\"cmd\":\"param\",\"params\":{\"slot\":9},\"id\":\"pm\"}\n",
    );
    let state = exchange(
        &mut run,
        "{\"cmd\":\"state\",\"id\":\"s\"}\n",
        "the paused state",
    );
    assert_eq!(state["state"]["paused"], true, "{state}");
    assert_eq!(state["state"]["tick"], paused_tick, "{state}");

    run.close_stdin();
    let output = run.finish();
    assert_paused_eof_stops(&output, Some(paused_tick));
}

#[test]
fn closing_stdin_while_paused_in_an_unpaced_run_stops_and_reports_it() {
    let dir = scratch("pause-eof-unpaced");
    let image = write_image(&dir);
    write_image_named(&dir, "other.csp", OTHER);
    let input = "{\"cmd\":\"pause\"}\n{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"sw\"}\n{\"cmd\":\"param\",\"params\":{\"slot\":9},\"id\":\"pm\"}\n";

    let output = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--actions"),
            dir.as_os_str(),
            OsStr::new("--director"),
            OsStr::new("--unpaced"),
            OsStr::new("--ticks"),
            OsStr::new("1000000"),
            OsStr::new("--report"),
            OsStr::new("json"),
        ],
        input,
    );

    assert_paused_eof_stops(&output, None);
}

#[test]
fn resume_queues_the_rest_of_its_batch_before_the_next_tick() {
    let dir = scratch("pause-resume-batch");
    let image = write_image(&dir);
    write_image_named(&dir, "other.csp", OTHER);
    write_image_named(&dir, "act.csp", PARAM);
    let trace = dir.join("paused.tsv");

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("12"),
        OsStr::new("--trace-file"),
        trace.as_os_str(),
    ]);
    let pause = exchange(
        &mut run,
        "{\"cmd\":\"pause\",\"id\":\"p\"}\n",
        "the pause response",
    );
    assert_eq!(pause["ok"], true, "{pause}");
    let paused_tick = pause["tick"].as_u64().expect("a tick");
    assert!(paused_tick < 5, "the pause lands early: {paused_tick}");

    run.send(
        "{\"cmd\":\"pause\",\"id\":\"p2\"}\n{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"a\"}\n{\"cmd\":\"resume\",\"id\":\"r\"}\n{\"cmd\":\"switch\",\"action\":\"act.csp\",\"id\":\"b\"}\n{\"cmd\":\"state\",\"id\":\"s\"}\n",
    );
    let next = |run: &mut Interactive, what: &str| -> Value {
        let line = run.next_line(what);
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("non-JSON stdout line: {line}"))
    };

    let repeated = next(&mut run, "the repeated pause response");
    assert_eq!(repeated["cmd"], "pause", "{repeated}");
    assert_eq!(repeated["paused"], true, "{repeated}");
    assert_eq!(repeated["tick"], paused_tick, "{repeated}");

    let resumed = next(&mut run, "the resume response");
    assert_eq!(resumed["cmd"], "resume", "{resumed}");
    assert_eq!(resumed["paused"], false, "{resumed}");
    assert_eq!(resumed["tick"], paused_tick, "{resumed}");

    let state = next(&mut run, "the state at the resume boundary");
    assert_eq!(state["cmd"], "state", "{state}");
    assert_eq!(state["tick"], paused_tick, "{state}");
    assert_eq!(state["state"]["paused"], false, "{state}");
    assert_eq!(state["state"]["tick"], paused_tick, "{state}");

    let first = next(&mut run, "the first switch response");
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(first["cmd"], "switch", "{first}");
    assert_eq!(first["id"], "a", "{first}");
    assert_eq!(first["action"], "other.csp", "{first}");
    let first_tick = first["tick"].as_u64().expect("a tick");
    assert_eq!(first_tick, paused_tick + 1, "{first}");

    let second = next(&mut run, "the second switch response");
    assert_eq!(second["ok"], true, "{second}");
    assert_eq!(second["cmd"], "switch", "{second}");
    assert_eq!(second["id"], "b", "{second}");
    assert_eq!(second["action"], "act.csp", "{second}");
    let second_tick = second["tick"].as_u64().expect("a tick");
    assert_eq!(second_tick, first_tick + 1, "{second}");

    run.close_stdin();
    let output = run.finish();
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    let source_baseline = dir.join("source.tsv");
    let source = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--ticks"),
            OsStr::new("12"),
            OsStr::new("--unpaced"),
            OsStr::new("--trace-file"),
            source_baseline.as_os_str(),
        ],
        "",
    );
    assert!(source.status.success(), "stderr: {}", stderr(&source));

    let other_baseline = dir.join("other.tsv");
    let other_image = dir.join("other.csp");
    let other = run_with_input(
        &[
            OsStr::new("-i"),
            other_image.as_os_str(),
            OsStr::new("--ticks"),
            OsStr::new("12"),
            OsStr::new("--unpaced"),
            OsStr::new("--trace-file"),
            other_baseline.as_os_str(),
        ],
        "",
    );
    assert!(other.status.success(), "stderr: {}", stderr(&other));

    let param_baseline = dir.join("param.tsv");
    let param_image = dir.join("act.csp");
    let param = run_with_input(
        &[
            OsStr::new("-i"),
            param_image.as_os_str(),
            OsStr::new("--ticks"),
            OsStr::new("12"),
            OsStr::new("--unpaced"),
            OsStr::new("--trace-file"),
            param_baseline.as_os_str(),
        ],
        "",
    );
    assert!(param.status.success(), "stderr: {}", stderr(&param));

    let rows: Vec<String> = fs::read_to_string(&trace)
        .expect("the trace reads")
        .lines()
        .map(str::to_owned)
        .collect();
    let source_rows: Vec<String> = fs::read_to_string(&source_baseline)
        .expect("the source baseline reads")
        .lines()
        .map(str::to_owned)
        .collect();
    let other_rows: Vec<String> = fs::read_to_string(&other_baseline)
        .expect("the other baseline reads")
        .lines()
        .map(str::to_owned)
        .collect();
    let param_rows: Vec<String> = fs::read_to_string(&param_baseline)
        .expect("the param baseline reads")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(rows.len(), 13, "the trace covers 12 ticks: {rows:?}");
    assert_eq!(rows[0], source_rows[0], "header");
    for tick in 0..12u64 {
        let index = tick as usize + 1;
        let expected = if tick < first_tick {
            &source_rows[index]
        } else if tick < second_tick {
            &other_rows[index]
        } else {
            &param_rows[index]
        };
        assert_eq!(&rows[index], expected, "tick {tick}: {rows:?}");
    }
}

#[test]
fn pause_freezes_the_stdout_trace_until_resumed() {
    let dir = scratch("pause-trace-stdout");
    let image = write_image(&dir);

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("20"),
        OsStr::new("--trace"),
    ]);
    run.send("{\"cmd\":\"pause\",\"id\":\"p\"}\n");
    let pause = loop {
        let line = run.next_line("the pause response");
        if line.starts_with('{') {
            break serde_json::from_str::<Value>(&line).expect("director lines are JSON");
        }
    };
    assert_eq!(pause["cmd"], "pause", "{pause}");
    assert_eq!(pause["ok"], true, "{pause}");
    assert_eq!(pause["paused"], true, "{pause}");

    run.send("{\"cmd\":\"state\",\"id\":\"s\"}\n");
    let paused_line = run.next_line("the paused state");
    assert!(
        paused_line.starts_with('{'),
        "a trace row while paused: {paused_line}"
    );
    let paused_state: Value =
        serde_json::from_str(&paused_line).expect("the state response is JSON");
    assert_eq!(paused_state["cmd"], "state", "{paused_state}");
    assert_eq!(paused_state["state"]["paused"], true, "{paused_state}");
    let paused_tick = paused_state["state"]["tick"].as_u64().expect("a tick");

    thread::sleep(Duration::from_millis(120));
    run.send("{\"cmd\":\"resume\",\"id\":\"r\"}\n");
    let resumed_line = run.next_line("the resume response");
    assert!(
        resumed_line.starts_with('{'),
        "a trace row while paused: {resumed_line}"
    );
    let resumed: Value = serde_json::from_str(&resumed_line).expect("the resume response is JSON");
    assert_eq!(resumed["cmd"], "resume", "{resumed}");
    assert_eq!(resumed["paused"], false, "{resumed}");
    assert_eq!(resumed["tick"], paused_tick, "{resumed}");

    run.close_stdin();
    let output = run.finish();
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    let text = stdout(&output);
    assert!(text.starts_with("tick\tbrow_l\tbrow_r\n"), "stdout: {text}");
    let trace: Vec<&str> = text.lines().filter(|line| !line.starts_with('{')).collect();
    assert_eq!(trace.len(), 21, "stdout: {text}");

    let baseline = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--ticks"),
            OsStr::new("20"),
            OsStr::new("--unpaced"),
            OsStr::new("--trace"),
        ],
        "",
    );
    assert!(baseline.status.success(), "stderr: {}", stderr(&baseline));
    assert_eq!(trace.join("\n") + "\n", stdout(&baseline));
}

#[test]
fn a_decision_log_replay_with_the_director_allows_pause_and_resume() {
    let dir = scratch("replay-director-pause");
    let image = write_image(&dir);
    write_image_named(&dir, "other.csp", OTHER);
    let decisions = dir.join("decisions.jsonl");

    let mut run = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("20"),
        OsStr::new("--decisions"),
        decisions.as_os_str(),
    ]);
    let switched = exchange(
        &mut run,
        "{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"sw\"}\n",
        "the switch response",
    );
    assert_eq!(switched["ok"], true, "{switched}");
    run.close_stdin();
    let recorded = run.finish();
    assert!(recorded.status.success(), "stderr: {}", stderr(&recorded));

    let baseline_trace = dir.join("baseline.tsv");
    let baseline = run_with_input(
        &[
            OsStr::new("-i"),
            image.as_os_str(),
            OsStr::new("--actions"),
            dir.as_os_str(),
            OsStr::new("--replay"),
            decisions.as_os_str(),
            OsStr::new("--ticks"),
            OsStr::new("20"),
            OsStr::new("--trace-file"),
            baseline_trace.as_os_str(),
            OsStr::new("--json"),
        ],
        "",
    );
    assert!(baseline.status.success(), "stderr: {}", stderr(&baseline));

    let replay_trace = dir.join("replay.tsv");
    let mut replay = Interactive::spawn(&[
        OsStr::new("-i"),
        image.as_os_str(),
        OsStr::new("--actions"),
        dir.as_os_str(),
        OsStr::new("--replay"),
        decisions.as_os_str(),
        OsStr::new("--director"),
        OsStr::new("--ticks"),
        OsStr::new("20"),
        OsStr::new("--trace-file"),
        replay_trace.as_os_str(),
        OsStr::new("--json"),
    ]);
    let pause = exchange(
        &mut replay,
        "{\"cmd\":\"pause\",\"id\":\"p\"}\n",
        "the replay pause response",
    );
    assert_eq!(pause["ok"], true, "{pause}");
    assert_eq!(pause["cmd"], "pause", "{pause}");
    assert_eq!(pause["paused"], true, "{pause}");
    let paused_tick = pause["tick"].as_u64().expect("a tick");

    thread::sleep(Duration::from_millis(80));
    let state = exchange(
        &mut replay,
        "{\"cmd\":\"state\",\"id\":\"s\"}\n",
        "the paused replay state",
    );
    assert_eq!(state["state"]["paused"], true, "{state}");
    assert_eq!(state["state"]["tick"], paused_tick, "{state}");

    for (cmd, id, command) in [
        (
            "switch",
            "sw2",
            "{\"cmd\":\"switch\",\"action\":\"other.csp\",\"id\":\"sw2\"}\n",
        ),
        (
            "param",
            "pm",
            "{\"cmd\":\"param\",\"params\":{\"slot\":9},\"id\":\"pm\"}\n",
        ),
    ] {
        let failure = exchange(&mut replay, command, "the replay refusal");
        assert_eq!(failure["ok"], false, "{failure}");
        assert_eq!(failure["cmd"], cmd, "{failure}");
        assert_eq!(failure["id"], id, "{failure}");
        assert_eq!(
            failure["error"]["code"], "rt.director-replaying",
            "{failure}"
        );
    }

    let resumed = exchange(
        &mut replay,
        "{\"cmd\":\"resume\",\"id\":\"r\"}\n",
        "the replay resume response",
    );
    assert_eq!(resumed["ok"], true, "{resumed}");
    assert_eq!(resumed["paused"], false, "{resumed}");
    assert_eq!(resumed["tick"], paused_tick, "{resumed}");

    replay.close_stdin();
    let with_director = replay.finish();
    assert!(
        with_director.status.success(),
        "stderr: {}",
        stderr(&with_director)
    );
    assert_eq!(
        fs::read(&replay_trace).expect("the replay trace reads"),
        fs::read(&baseline_trace).expect("the baseline trace reads"),
        "the replayed trajectory is unchanged by pause and resume"
    );
    assert_eq!(
        stderr(&with_director),
        stderr(&baseline),
        "the replay diagnostics match"
    );
}
