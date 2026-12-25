//! One run's lifecycle: open, drive, then describe what happened.

use cyberspine_diag::Diagnostics;
use cyberspine_run_report::{InstanceReport, Outcome, RunReport};
use cyberspine_runtime::{
    ArbiterSlot, Backend, Report, RigPolicy, Runtime, RuntimeError, into_diagnostic,
};

use crate::arbiter::open_arbiter;
use crate::drive::drive;
use crate::error::Error;
use crate::options::{Options, TraceOutput};
use crate::trace::Trace;

/// Drive the VM, then describe what happened.
pub(crate) fn run_session<B: Backend, P: RigPolicy>(
    mut runtime: Runtime<B, P>,
    options: &Options,
    sink: &mut Diagnostics,
    on_event: &mut dyn FnMut(&Report),
    arbiter: Option<ArbiterSlot>,
) -> (RunReport, Option<Error>) {
    let result = run_loop(&mut runtime, options, sink, on_event, arbiter);

    let outcome = match &result {
        Ok(ending) => ending.outcome(),
        Err(error) => error.outcome(),
    };

    let report = RunReport {
        outcome,
        ticks: runtime.now(),
        dt: runtime.dt(),
        overruns: runtime.overruns(),
        instances: runtime
            .loaded()
            .iter()
            .map(|loaded| InstanceReport {
                id: loaded.id.get(),
                layer: loaded.layer,
                action: loaded.action.to_string(),
            })
            .collect(),
    };

    // An arbiter that died mid-run leaves every later interrupt on the fallback,
    // so the run is not the one that was asked for. The rest of the VM still
    // finishes; the exit code says what happened.
    let result = match (result, runtime.take_failure()) {
        (Ok(_), Some(error)) => Err(Error::Arbiter(error)),
        (result, _) => result,
    };

    // "Rounds were never applied" is only noise when the run did not end on its
    // own terms: a replay cut short by Ctrl-C or by a fault did not diverge.
    if matches!(result, Ok(Ending::Budget | Ending::Halted)) {
        for notice in runtime.take_notices() {
            sink.push(into_diagnostic(notice));
        }
    }

    match runtime.finish() {
        Ok(()) => (report, result.err()),
        Err(error) => {
            let run = result.err().map(Box::new);
            let error = match error {
                RuntimeError::Decisions(source) => Error::Decisions { source, run },
                RuntimeError::Tape(source) => Error::Tape(source),
                RuntimeError::Backend(source) => Error::Backend(source),
            };
            (report, Some(error))
        }
    }
}

/// Why the loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ending {
    /// The tick budget ran out.
    Budget,
    /// Every instance halted, so `--until-halt` was satisfied.
    Halted,
    /// Ctrl-C, or the trace's reader closed the pipe: the configured end was
    /// not reached, and nothing about the run is wrong.
    Stopped,
}

impl Ending {
    pub(crate) fn outcome(self) -> Outcome {
        match self {
            Self::Budget => Outcome::Budget,
            Self::Halted => Outcome::Halted,
            Self::Stopped => Outcome::Stopped,
        }
    }
}

pub(crate) fn run_loop<B: Backend, P: RigPolicy>(
    runtime: &mut Runtime<B, P>,
    options: &Options,
    sink: &mut Diagnostics,
    on_event: &mut dyn FnMut(&Report),
    arbiter: Option<ArbiterSlot>,
) -> Result<Ending, Error> {
    if !options.quiet {
        let shape = runtime.shape();
        eprintln!(
            "body: {} float muscle(s), {} integer muscle(s), {} float sensor(s), {} integer sensor(s)",
            shape.muscles_f, shape.muscles_i, shape.sensors_f, shape.sensors_i
        );
        eprintln!(
            "rig: {} at {} Hz, {} instance(s)",
            runtime.records().loads().rig(),
            runtime.hz(),
            runtime.loaded().len()
        );
        for loaded in runtime.loaded() {
            eprintln!(
                "  instance {}: layer {}, {}",
                loaded.id, loaded.layer, loaded.action
            );
        }
    }

    // A `--var` no initial image consumes is not an error (an arbiter may load
    // an action that needs it), but a typo should be visible.
    let unused = runtime.unused_params();
    if !unused.is_empty() {
        eprintln!(
            "warning: no loaded image declares --var {}; it may be for an action an arbiter loads later",
            unused.join(", ")
        );
    }

    let names = runtime.records().loads().names();
    let mut trace = match &options.trace {
        TraceOutput::Off => None,
        TraceOutput::Stdout => Some(Trace::stdout(names)),
        TraceOutput::File(path) => Some(Trace::file(path, names)?),
    };
    if let Some(trace) = trace.as_mut() {
        trace.header()?;
        runtime.set_trace_capacity(64);
        runtime.set_tracing(true);
    }
    if trace.as_ref().is_some_and(Trace::is_broken) {
        return Ok(Ending::Stopped);
    }

    // `--ticks 0` means "load and validate, do not tick", so it must still open
    // the arbiter, the action directory and the decision log.
    let slot = match arbiter {
        Some(slot) => slot,
        None => open_arbiter(options, runtime.rig())?,
    };
    for notice in runtime.set_arbiter(slot) {
        sink.push(into_diagnostic(notice));
    }

    drive(runtime, options, &mut trace, on_event, sink)
}
