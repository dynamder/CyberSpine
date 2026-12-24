//! The director channel: JSON Lines commands on stdin, responses on stdout.

use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread;
use std::time::Duration;

use cyberspine_arbiter::Sensors;
use cyberspine_core::exec::Status;
use cyberspine_diag::{Code, SCHEMA};
use cyberspine_runtime::{Backend, RigPolicy, Runtime};
use serde::Serialize;
use serde_json::Value;

const RT_DIRECTOR_BAD_REQUEST: Code = Code::new("rt.director-bad-request");
const RT_DIRECTOR_UNKNOWN_COMMAND: Code = Code::new("rt.director-unknown-command");
const RT_DIRECTOR_READ: Code = Code::new("rt.director-read");

const CTRL_C_POLL: Duration = Duration::from_millis(50);

pub(crate) struct Director {
    commands: Receiver<Message>,
    interactive: bool,
    closed: bool,
}

enum Message {
    State {
        id: Option<Value>,
    },
    Error {
        cmd: Option<String>,
        id: Option<Value>,
        code: Code,
        message: String,
    },
}

impl Director {
    pub fn spawn() -> io::Result<Self> {
        let (sender, commands) = mpsc::channel();
        thread::Builder::new()
            .name("director-stdin".into())
            .spawn(move || read_commands(&sender))?;
        Ok(Self {
            commands,
            interactive: io::stdin().is_terminal(),
            closed: false,
        })
    }

    pub fn drain<B: Backend, P: RigPolicy>(&mut self, runtime: &Runtime<B, P>) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        loop {
            match self.commands.try_recv() {
                Ok(message) => answer(runtime, message)?,
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => {
                    self.closed = true;
                    return Ok(());
                }
            }
        }
    }

    /// Answer what is already queued, then, when stdin is piped, keep
    /// answering until EOF or Ctrl-C; an interactive terminal exits after
    /// the drain.
    pub fn finish<B: Backend, P: RigPolicy>(
        &mut self,
        runtime: &Runtime<B, P>,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        self.drain(runtime)?;
        if self.interactive || self.closed || stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        loop {
            // Polled only so Ctrl-C can break the wait; the wait is otherwise unbounded.
            match self.commands.recv_timeout(CTRL_C_POLL) {
                Ok(message) => answer(runtime, message)?,
                Err(RecvTimeoutError::Timeout) => {
                    if stop.load(Ordering::SeqCst) {
                        return Ok(());
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.closed = true;
                    return Ok(());
                }
            }
        }
    }
}

fn answer<B: Backend, P: RigPolicy>(runtime: &Runtime<B, P>, message: Message) -> io::Result<()> {
    match message {
        Message::State { id } => answer_state(runtime, id.as_ref()),
        Message::Error {
            cmd,
            id,
            code,
            message,
        } => answer_error(runtime, cmd.as_deref(), id.as_ref(), &code, &message),
    }
}

fn read_commands(sender: &Sender<Message>) {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let message = match input.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => match std::str::from_utf8(&line) {
                Ok(text) => parse(text),
                Err(_) => error_message(
                    None,
                    None,
                    RT_DIRECTOR_BAD_REQUEST,
                    "the line is not valid UTF-8".into(),
                ),
            },
            Err(error) => {
                let _ = sender.send(Message::Error {
                    cmd: None,
                    id: None,
                    code: RT_DIRECTOR_READ,
                    message: format!("stdin could not be read: {error}"),
                });
                break;
            }
        };
        if sender.send(message).is_err() {
            break;
        }
    }
}

fn parse(line: &str) -> Message {
    let value: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(error) => {
            return error_message(
                None,
                None,
                RT_DIRECTOR_BAD_REQUEST,
                format!("the line is not valid JSON: {error}"),
            );
        }
    };
    let Value::Object(mut fields) = value else {
        return error_message(
            None,
            None,
            RT_DIRECTOR_BAD_REQUEST,
            "a command must be a JSON object".into(),
        );
    };
    let id = fields.remove("id");
    let cmd = match fields.remove("cmd") {
        Some(Value::String(cmd)) => cmd,
        Some(_) => {
            return error_message(
                None,
                id,
                RT_DIRECTOR_BAD_REQUEST,
                "`cmd` must be a string".into(),
            );
        }
        None => {
            return error_message(None, id, RT_DIRECTOR_BAD_REQUEST, "missing `cmd`".into());
        }
    };
    match cmd.as_str() {
        "state" => Message::State { id },
        _ => {
            let message = format!("unknown command `{cmd}`");
            error_message(Some(cmd), id, RT_DIRECTOR_UNKNOWN_COMMAND, message)
        }
    }
}

fn error_message(cmd: Option<String>, id: Option<Value>, code: Code, message: String) -> Message {
    Message::Error {
        cmd,
        id,
        code,
        message,
    }
}

#[derive(Serialize)]
struct StateResponse<'a> {
    schema: u32,
    kind: &'static str,
    cmd: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a Value>,
    ok: bool,
    tick: u64,
    state: Snapshot<'a>,
}

#[derive(Serialize)]
struct Snapshot<'a> {
    tick: u64,
    hz: u32,
    instances: Vec<InstanceSnapshot<'a>>,
    sensors: &'a Sensors,
}

#[derive(Serialize)]
struct InstanceSnapshot<'a> {
    id: u64,
    action: &'a str,
    layer: u16,
    status: &'static str,
    vars: Variables<'a>,
}

#[derive(Serialize)]
struct Variables<'a> {
    #[serde(serialize_with = "floats::serialize")]
    f: &'a [f32],
    i: &'a [i32],
    s: Vec<&'a str>,
}

#[derive(Serialize)]
struct ErrorResponse<'a> {
    schema: u32,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cmd: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a Value>,
    ok: bool,
    tick: u64,
    error: ErrorBody<'a>,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    message: &'a str,
}

fn answer_state<B: Backend, P: RigPolicy>(
    runtime: &Runtime<B, P>,
    id: Option<&Value>,
) -> io::Result<()> {
    let state = snapshot(runtime);
    let response = StateResponse {
        schema: SCHEMA,
        kind: "director",
        cmd: "state",
        id,
        ok: true,
        tick: state.tick,
        state,
    };
    write_line(&response)
}

fn answer_error<B: Backend, P: RigPolicy>(
    runtime: &Runtime<B, P>,
    cmd: Option<&str>,
    id: Option<&Value>,
    code: &Code,
    message: &str,
) -> io::Result<()> {
    let response = ErrorResponse {
        schema: SCHEMA,
        kind: "director",
        cmd,
        id,
        ok: false,
        tick: runtime.now(),
        error: ErrorBody {
            code: code.as_str(),
            message,
        },
    };
    write_line(&response)
}

fn write_line(response: &impl Serialize) -> io::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, response).map_err(io::Error::other)?;
    out.write_all(b"\n")
}

fn snapshot<B: Backend, P: RigPolicy>(runtime: &Runtime<B, P>) -> Snapshot<'_> {
    Snapshot {
        tick: runtime.now(),
        hz: runtime.hz().get(),
        instances: runtime
            .scheduler()
            .coroutines()
            .iter()
            .map(|coroutine| InstanceSnapshot {
                id: coroutine.id().get(),
                action: coroutine.action(),
                layer: coroutine.layer(),
                status: status_name(coroutine.status()),
                vars: Variables {
                    f: coroutine.vars_f(),
                    i: coroutine.vars_i(),
                    s: runtime.string_vars(coroutine.id()).unwrap_or_default(),
                },
            })
            .collect(),
        sensors: runtime.latest_sensors(),
    }
}

fn status_name(status: Status) -> &'static str {
    match status {
        Status::Suspended => "suspended",
        Status::Parked => "parked",
        Status::Halted => "halted",
        Status::Faulted => "faulted",
    }
}

/// Non-finite floats cross as their Display spelling, matching the sensor JSON
/// (`docs/isa.md` §G9).
mod floats {
    use serde::{Serialize, Serializer};

    #[derive(Serialize)]
    #[serde(untagged)]
    enum Open {
        Number(f32),
        Text(String),
    }

    pub fn serialize<S: Serializer>(values: &[f32], serializer: S) -> Result<S::Ok, S::Error> {
        values
            .iter()
            .map(|&value| {
                if value.is_finite() {
                    Open::Number(value)
                } else {
                    Open::Text(value.to_string())
                }
            })
            .collect::<Vec<_>>()
            .serialize(serializer)
    }
}
