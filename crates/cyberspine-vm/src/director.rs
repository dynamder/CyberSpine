//! The director channel: JSON Lines commands on stdin, responses on stdout.

use std::collections::VecDeque;
use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread;
use std::time::Duration;

use cyberspine_arbiter::Sensors;
use cyberspine_core::exec::Status;
use cyberspine_diag::{Code, Coded, Diagnostic, Diagnostics, SCHEMA};
use cyberspine_run_report::Outcome;
use cyberspine_runtime::runtime::{DirectorCommand, DirectorError, DirectorOutcome};
use cyberspine_runtime::{Backend, InstanceId, Params, RigPolicy, Runtime};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::options::RulingSource;

const RT_DIRECTOR_BAD_REQUEST: Code = Code::new("rt.director-bad-request");
const RT_DIRECTOR_UNKNOWN_COMMAND: Code = Code::new("rt.director-unknown-command");
const RT_DIRECTOR_READ: Code = Code::new("rt.director-read");
const RT_DIRECTOR_UNPAIRED: Code = Code::new("rt.director-unpaired-outcome");
const RT_DIRECTOR_REPLAYING: Code = Code::new("rt.director-replaying");
const RT_DIRECTOR_PAUSED_EOF: Code = Code::new("rt.director-paused-eof");

const CTRL_C_POLL: Duration = Duration::from_millis(50);

pub(crate) struct Director {
    commands: Receiver<Message>,
    pending: VecDeque<Pending>,
    interactive: bool,
    closed: bool,
    paused: bool,
    ended: Option<Outcome>,
    rulings: RulingSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hold {
    Running,
    Resumed,
    Stopped,
}

struct Pending {
    cmd: &'static str,
    id: Option<Value>,
}

enum Message {
    State {
        id: Option<Value>,
    },
    Pause {
        id: Option<Value>,
    },
    Resume {
        id: Option<Value>,
    },
    Switch {
        action: Box<str>,
        instance: Option<InstanceId>,
        id: Option<Value>,
    },
    Param {
        params: Params,
        instance: Option<InstanceId>,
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
    pub fn spawn(rulings: RulingSource) -> io::Result<Self> {
        let (sender, commands) = mpsc::channel();
        thread::Builder::new()
            .name("director-stdin".into())
            .spawn(move || read_commands(&sender))?;
        Ok(Self {
            commands,
            pending: VecDeque::new(),
            interactive: io::stdin().is_terminal(),
            closed: false,
            paused: false,
            ended: None,
            rulings,
        })
    }

    pub fn drain<B: Backend, P: RigPolicy>(
        &mut self,
        runtime: &mut Runtime<B, P>,
    ) -> io::Result<()> {
        self.drain_until(runtime)
    }

    /// Answer the outcomes of rulings applied since the last call.
    pub fn answer_outcomes<B: Backend, P: RigPolicy>(
        &mut self,
        runtime: &mut Runtime<B, P>,
    ) -> io::Result<()> {
        for outcome in runtime.take_director_outcomes() {
            match self.pending.pop_front() {
                Some(pending) => answer_outcome(outcome, &pending)?,
                None => answer_unpaired(&outcome)?,
            }
        }
        Ok(())
    }

    /// Block while paused, answering commands, until resumed, Ctrl-C, or stdin ends.
    pub fn hold<B: Backend, P: RigPolicy>(
        &mut self,
        runtime: &mut Runtime<B, P>,
        stop: &AtomicBool,
        sink: &mut Diagnostics,
    ) -> io::Result<Hold> {
        if !self.paused {
            return Ok(Hold::Running);
        }
        loop {
            if !self.paused {
                self.drain_until(runtime)?;
                if !self.paused {
                    return Ok(Hold::Resumed);
                }
            }
            if stop.load(Ordering::SeqCst) {
                return Ok(Hold::Stopped);
            }
            if self.closed {
                sink.push(Diagnostic::warning(
                    RT_DIRECTOR_PAUSED_EOF,
                    "the director channel's stdin ended while the run was paused, so it can no longer be resumed; stopping",
                ));
                return Ok(Hold::Stopped);
            }
            match self.commands.recv_timeout(CTRL_C_POLL) {
                Ok(message) => self.handle(runtime, message)?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => self.closed = true,
            }
        }
    }

    /// Answer what is already queued, then, when stdin is piped, keep
    /// answering until EOF or Ctrl-C; an interactive terminal exits after
    /// the drain.
    pub fn finish<B: Backend, P: RigPolicy>(
        &mut self,
        runtime: &mut Runtime<B, P>,
        stop: &AtomicBool,
        outcome: Outcome,
    ) -> io::Result<()> {
        self.ended = Some(outcome);
        self.answer_outcomes(runtime)?;
        while let Some(pending) = self.pending.pop_front() {
            answer_unapplied(runtime.now(), pending.cmd, pending.id.as_ref())?;
        }
        self.drain_until(runtime)?;
        if self.interactive || self.closed || stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        loop {
            // Polled only so Ctrl-C can break the wait; the wait is otherwise unbounded.
            match self.commands.recv_timeout(CTRL_C_POLL) {
                Ok(message) => self.handle(runtime, message)?,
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

    fn drain_until<B: Backend, P: RigPolicy>(
        &mut self,
        runtime: &mut Runtime<B, P>,
    ) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        loop {
            match self.commands.try_recv() {
                Ok(message) => self.handle(runtime, message)?,
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => {
                    self.closed = true;
                    return Ok(());
                }
            }
        }
    }

    fn handle<B: Backend, P: RigPolicy>(
        &mut self,
        runtime: &mut Runtime<B, P>,
        message: Message,
    ) -> io::Result<()> {
        match message {
            Message::State { id } => self.answer_state(runtime, id.as_ref()),
            Message::Pause { id } => {
                if self.ended.is_some() {
                    return answer_unapplied(runtime.now(), "pause", id.as_ref());
                }
                self.paused = true;
                answer_control(runtime.now(), "pause", id.as_ref(), self.paused)
            }
            Message::Resume { id } => {
                if self.ended.is_some() {
                    return answer_unapplied(runtime.now(), "resume", id.as_ref());
                }
                self.paused = false;
                answer_control(runtime.now(), "resume", id.as_ref(), self.paused)
            }
            Message::Error {
                cmd,
                id,
                code,
                message,
            } => answer_error(runtime, cmd.as_deref(), id.as_ref(), &code, &message),
            Message::Switch {
                action,
                instance,
                id,
            } => {
                if self.rulings == RulingSource::Replayed {
                    return answer_replaying(runtime.now(), "switch", id.as_ref());
                }
                if self.ended.is_some() {
                    return answer_unapplied(runtime.now(), "switch", id.as_ref());
                }
                runtime.direct(DirectorCommand::Switch { action, instance });
                self.pending.push_back(Pending { cmd: "switch", id });
                Ok(())
            }
            Message::Param {
                params,
                instance,
                id,
            } => {
                if self.rulings == RulingSource::Replayed {
                    return answer_replaying(runtime.now(), "param", id.as_ref());
                }
                if self.ended.is_some() {
                    return answer_unapplied(runtime.now(), "param", id.as_ref());
                }
                runtime.direct(DirectorCommand::Param { params, instance });
                self.pending.push_back(Pending { cmd: "param", id });
                Ok(())
            }
        }
    }

    fn answer_state<B: Backend, P: RigPolicy>(
        &self,
        runtime: &Runtime<B, P>,
        id: Option<&Value>,
    ) -> io::Result<()> {
        let state = snapshot(runtime, self.paused, self.ended);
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
        "pause" => Message::Pause { id },
        "resume" => Message::Resume { id },
        "switch" => parse_switch(fields, id),
        "param" => parse_param(fields, id),
        _ => {
            let message = format!("unknown command `{cmd}`");
            error_message(Some(cmd), id, RT_DIRECTOR_UNKNOWN_COMMAND, message)
        }
    }
}

fn parse_switch(mut fields: Map<String, Value>, id: Option<Value>) -> Message {
    let cmd = Some("switch".to_owned());
    let action = match fields.remove("action") {
        Some(Value::String(action)) => action.into_boxed_str(),
        Some(_) => {
            return error_message(
                cmd,
                id,
                RT_DIRECTOR_BAD_REQUEST,
                "`action` must be a string".into(),
            );
        }
        None => return error_message(cmd, id, RT_DIRECTOR_BAD_REQUEST, "missing `action`".into()),
    };
    let instance = match parse_instance(fields.remove("instance")) {
        Ok(instance) => instance,
        Err(message) => return error_message(cmd, id, RT_DIRECTOR_BAD_REQUEST, message),
    };
    Message::Switch {
        action,
        instance,
        id,
    }
}

fn parse_param(mut fields: Map<String, Value>, id: Option<Value>) -> Message {
    let cmd = Some("param".to_owned());
    let params = match fields.remove("params") {
        Some(Value::Object(params)) => params,
        Some(_) => {
            return error_message(
                cmd,
                id,
                RT_DIRECTOR_BAD_REQUEST,
                "`params` must be an object".into(),
            );
        }
        None => return error_message(cmd, id, RT_DIRECTOR_BAD_REQUEST, "missing `params`".into()),
    };
    let mut bindings = Params::default();
    for (name, value) in params {
        let text = match value {
            Value::String(text) => text,
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
            _ => {
                return error_message(
                    cmd,
                    id,
                    RT_DIRECTOR_BAD_REQUEST,
                    format!("`{name}` must be a string, number or boolean"),
                );
            }
        };
        bindings.insert(name, text);
    }
    let instance = match parse_instance(fields.remove("instance")) {
        Ok(instance) => instance,
        Err(message) => return error_message(cmd, id, RT_DIRECTOR_BAD_REQUEST, message),
    };
    Message::Param {
        params: bindings,
        instance,
        id,
    }
}

fn parse_instance(value: Option<Value>) -> Result<Option<InstanceId>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .map(|raw| Some(InstanceId::new(raw)))
            .ok_or_else(|| "`instance` must be a non-negative integer".into()),
        Some(_) => Err("`instance` must be a non-negative integer".into()),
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
    paused: bool,
    ended: bool,
    outcome: Option<&'static str>,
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
struct ControlResponse<'a> {
    schema: u32,
    kind: &'static str,
    cmd: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a Value>,
    ok: bool,
    tick: u64,
    paused: bool,
}

#[derive(Serialize)]
struct RulingResponse<'a> {
    schema: u32,
    kind: &'static str,
    cmd: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a Value>,
    ok: bool,
    tick: u64,
    ticket: u64,
    action: &'a str,
    instance: u64,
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

fn answer_control(tick: u64, cmd: &str, id: Option<&Value>, paused: bool) -> io::Result<()> {
    let response = ControlResponse {
        schema: SCHEMA,
        kind: "director",
        cmd,
        id,
        ok: true,
        tick,
        paused,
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
    answer_failure(cmd, id, runtime.now(), code.as_str(), message)
}

fn answer_unapplied(tick: u64, cmd: &str, id: Option<&Value>) -> io::Result<()> {
    let error = DirectorError::Unapplied;
    answer_failure(
        Some(cmd),
        id,
        tick,
        error.code().as_str(),
        &error.to_string(),
    )
}

fn answer_replaying(tick: u64, cmd: &str, id: Option<&Value>) -> io::Result<()> {
    let message = format!(
        "this run is replaying recorded rulings; a live {cmd} would apply twice with the recording, so it is refused"
    );
    answer_failure(
        Some(cmd),
        id,
        tick,
        RT_DIRECTOR_REPLAYING.as_str(),
        &message,
    )
}

fn answer_outcome(outcome: DirectorOutcome, pending: &Pending) -> io::Result<()> {
    match outcome {
        DirectorOutcome::Applied {
            tick,
            ticket,
            action,
            instance,
        } => {
            let response = RulingResponse {
                schema: SCHEMA,
                kind: "director",
                cmd: pending.cmd,
                id: pending.id.as_ref(),
                ok: true,
                tick,
                ticket: ticket.get(),
                action: &action,
                instance: instance.get(),
            };
            write_line(&response)
        }
        DirectorOutcome::Failed { tick, error } => answer_failure(
            Some(pending.cmd),
            pending.id.as_ref(),
            tick,
            error.code().as_str(),
            &error.to_string(),
        ),
    }
}

fn answer_unpaired(outcome: &DirectorOutcome) -> io::Result<()> {
    let tick = match outcome {
        DirectorOutcome::Applied { tick, .. } | DirectorOutcome::Failed { tick, .. } => *tick,
    };
    answer_failure(
        None,
        None,
        tick,
        RT_DIRECTOR_UNPAIRED.as_str(),
        "a director outcome arrived without a queued command",
    )
}

fn answer_failure(
    cmd: Option<&str>,
    id: Option<&Value>,
    tick: u64,
    code: &str,
    message: &str,
) -> io::Result<()> {
    let response = ErrorResponse {
        schema: SCHEMA,
        kind: "director",
        cmd,
        id,
        ok: false,
        tick,
        error: ErrorBody { code, message },
    };
    write_line(&response)
}

fn write_line(response: &impl Serialize) -> io::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, response).map_err(io::Error::other)?;
    out.write_all(b"\n")
}

fn snapshot<B: Backend, P: RigPolicy>(
    runtime: &Runtime<B, P>,
    paused: bool,
    ended: Option<Outcome>,
) -> Snapshot<'_> {
    Snapshot {
        tick: runtime.now(),
        hz: runtime.hz().get(),
        paused,
        ended: ended.is_some(),
        outcome: ended.map(Outcome::as_str),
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
