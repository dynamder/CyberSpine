use std::io::{self, Write};

use cyberspine_arbiter::{Completion, Operation};
use cyberspine_report::AnchorJson;
use cyberspine_runtime::{Report, RoundTrace};
use serde::Serialize;

/// The interrupt/ruling stream as it happens.
///
/// These are not diagnostics: an interrupt is normal traffic, and a ruling is the
/// host answering it. They still go through the same renderer so that `--json`
/// describes the whole run in one vocabulary instead of half of it.
pub fn render(report: &Report, out: &mut impl Write) -> io::Result<()> {
    match report {
        Report::Interrupt {
            instance,
            action,
            pc,
            tick,
            reason,
            site,
            ..
        } => {
            write!(out, "interrupt: instance {instance} ({action}) at pc {pc}")?;
            if let Some(site) = site {
                write!(out, " ({site})")?;
            }
            writeln!(out, " tick {tick}: {reason}")
        }
        Report::Round {
            ticket: event,
            source,
            note,
            ..
        } => writeln!(out, "interrupt {event}: {source}: {note}"),
        Report::Finished {
            ticket: event,
            rounds,
            last: Some(last),
            note,
            ..
        } => {
            write!(
                out,
                "interrupt {event}: finished after {rounds} round(s), last: {}: {}",
                last.source, last.note
            )?;
            if !note.is_empty() && note.as_ref() != last.note.as_ref() {
                write!(out, " · {note}")?;
            }
            writeln!(out)
        }
        Report::Finished {
            ticket: event,
            last: None,
            note,
            ..
        } if !note.is_empty() => writeln!(out, "interrupt {event}: {note}"),
        Report::Finished { .. } => Ok(()),
        Report::Unknown { ticket: event } => {
            writeln!(out, "warning: the arbiter answered unknown event {event}")
        }
        Report::Abandoned { ticket: event } => writeln!(
            out,
            "warning: the arbiter will never answer event {event}; the fallback was applied"
        ),
        Report::Action {
            ticket: event,
            message,
        } => writeln!(out, "warning: event {event}: {message}"),
        Report::Carry {
            ticket: event,
            message,
        } => {
            writeln!(
                out,
                "warning: event {event} could not be carried: {message}"
            )
        }
        Report::Settlement { message } => {
            writeln!(
                out,
                "warning: the interrupt could not be settled: {message}"
            )
        }
        Report::Failed { cause } => writeln!(out, "warning: the arbiter failed: {cause}"),
    }
}

/// One event, one JSON line.
pub fn render_json(report: &Report, out: &mut impl Write) -> io::Result<()> {
    #[derive(Serialize)]
    struct Record<'a> {
        schema: u32,
        kind: &'static str,
        #[serde(flatten)]
        event: EventJson<'a>,
    }

    let record = Record {
        schema: cyberspine_diag::SCHEMA,
        kind: "event",
        event: EventJson::of(report),
    };
    serde_json::to_writer(&mut *out, &record).map_err(io::Error::other)?;
    out.write_all(b"\n")
}

#[derive(Debug, Serialize)]
#[serde(tag = "what", rename_all = "snake_case")]
enum EventJson<'a> {
    Interrupt {
        ticket: u64,
        instance: u64,
        action: &'a str,
        pc: usize,
        tick: u64,
        reason: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        site: Option<AnchorJson<'a>>,
    },
    Round {
        ticket: u64,
        tick: u64,
        round: usize,
        source: &'a str,
        note: &'a str,
        operations: &'a [Operation],
    },
    Finished {
        ticket: u64,
        tick: u64,
        rounds: usize,
        last: Option<LastJson<'a>>,
        note: &'a str,
        operations: &'a [Operation],
        completion: Completion,
    },
    Unknown {
        ticket: u64,
    },
    Abandoned {
        ticket: u64,
    },
    Action {
        ticket: u64,
        message: &'a str,
    },
    Carry {
        ticket: u64,
        message: &'a str,
    },
    Settlement {
        message: &'a str,
    },
    Failed {
        code: &'a str,
        message: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        help: Option<&'a str>,
    },
}

#[derive(Debug, Serialize)]
struct LastJson<'a> {
    source: &'a str,
    note: &'a str,
}

impl<'a> EventJson<'a> {
    fn of(report: &'a Report) -> Self {
        match report {
            Report::Interrupt {
                ticket,
                instance,
                action,
                pc,
                tick,
                reason,
                site,
            } => Self::Interrupt {
                ticket: ticket.get(),
                instance: instance.get(),
                action,
                pc: *pc,
                tick: *tick,
                reason,
                site: site.as_ref().map(AnchorJson::of),
            },
            Report::Round {
                ticket,
                tick,
                round,
                source,
                note,
                operations,
            } => Self::Round {
                ticket: ticket.get(),
                tick: *tick,
                round: *round,
                source,
                note,
                operations,
            },
            Report::Finished {
                ticket,
                tick,
                rounds,
                last,
                note,
                operations,
                completion,
            } => Self::Finished {
                ticket: ticket.get(),
                tick: *tick,
                rounds: *rounds,
                last: last.as_ref().map(LastJson::of),
                note,
                operations,
                completion: *completion,
            },
            Report::Unknown { ticket } => Self::Unknown {
                ticket: ticket.get(),
            },
            Report::Abandoned { ticket } => Self::Abandoned {
                ticket: ticket.get(),
            },
            Report::Action { ticket, message } => Self::Action {
                ticket: ticket.get(),
                message,
            },
            Report::Carry { ticket, message } => Self::Carry {
                ticket: ticket.get(),
                message,
            },
            Report::Settlement { message } => Self::Settlement { message },
            Report::Failed { cause } => Self::Failed {
                code: cause.code.as_str(),
                message: &cause.message,
                help: cause.help.as_deref(),
            },
        }
    }
}

impl<'a> LastJson<'a> {
    fn of(last: &'a RoundTrace) -> Self {
        Self {
            source: last.source.as_ref(),
            note: last.note.as_ref(),
        }
    }
}
