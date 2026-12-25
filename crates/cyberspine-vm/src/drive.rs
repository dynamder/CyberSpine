//! Advancing the runtime: pacing, Ctrl-C, trace draining and faults.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use cyberspine_diag::{Anchor, Diagnostic, Diagnostics, Site};
use cyberspine_runtime::{Backend, Report, RigPolicy, Runtime};

use crate::director::{Director, Hold};
use crate::error::Error;
use crate::options::{Options, RunMode, Stop};
use crate::session::Ending;
use crate::trace::Trace;

pub(crate) fn drive<B: Backend, P: RigPolicy>(
    runtime: &mut Runtime<B, P>,
    options: &Options,
    trace: &mut Option<Trace>,
    on_event: &mut dyn FnMut(&Report),
    sink: &mut Diagnostics,
) -> Result<Ending, Error> {
    let stop = Arc::new(AtomicBool::new(false));
    ctrlc::set_handler({
        let stop = Arc::clone(&stop);
        move || stop.store(true, Ordering::SeqCst)
    })?;

    let mut director = if options.director {
        runtime.set_sensor_retention(true);
        Some(Director::spawn(options.ruling_source()).map_err(Error::DirectorStart)?)
    } else {
        None
    };

    let result = run_mode(
        runtime,
        options,
        trace,
        on_event,
        &stop,
        &mut director,
        sink,
    );
    let outcome = match &result {
        Ok(ending) => ending.outcome(),
        Err(error) => error.outcome(),
    };
    let answered = match director.as_mut() {
        Some(director) => director.finish(runtime, &stop, outcome),
        None => Ok(()),
    }
    .map_err(Error::DirectorWrite);
    match result {
        Err(error) => Err(error),
        Ok(ending) => answered.map(|()| ending),
    }
}

fn run_mode<B: Backend, P: RigPolicy>(
    runtime: &mut Runtime<B, P>,
    options: &Options,
    trace: &mut Option<Trace>,
    on_event: &mut dyn FnMut(&Report),
    stop: &AtomicBool,
    director: &mut Option<Director>,
    sink: &mut Diagnostics,
) -> Result<Ending, Error> {
    match options.mode {
        RunMode::UnpacedTicks(ticks) => {
            for _ in 0..ticks {
                if interrupted(stop) {
                    return Ok(Ending::Stopped);
                }
                if service(director, runtime, stop, sink)? == Hold::Stopped {
                    return Ok(Ending::Stopped);
                }
                let reports = runtime.tick()?;
                if !observe(runtime, trace.as_mut(), reports, on_event)? {
                    return Ok(Ending::Stopped);
                }
                answer(director, runtime)?;
            }
            Ok(Ending::Budget)
        }
        RunMode::RealTime(Stop::Ticks(ticks)) => {
            let frame = Duration::from_secs_f32(runtime.dt());
            let mut deadline = Instant::now();
            for _ in 0..ticks {
                if interrupted(stop) {
                    return Ok(Ending::Stopped);
                }
                match service(director, runtime, stop, sink)? {
                    Hold::Stopped => return Ok(Ending::Stopped),
                    Hold::Resumed => deadline = Instant::now(),
                    Hold::Running => {}
                }
                deadline += frame;
                sleep_until(deadline);
                let reports = runtime.tick()?;
                if !observe(runtime, trace.as_mut(), reports, on_event)? {
                    return Ok(Ending::Stopped);
                }
                answer(director, runtime)?;
            }
            Ok(Ending::Budget)
        }
        RunMode::RealTime(mode) => {
            let frame = Duration::from_secs_f32(runtime.dt());
            let mut last = Instant::now();
            loop {
                if interrupted(stop) {
                    return Ok(Ending::Stopped);
                }
                match service(director, runtime, stop, sink)? {
                    Hold::Stopped => return Ok(Ending::Stopped),
                    Hold::Resumed => last = Instant::now(),
                    Hold::Running => {}
                }
                thread::sleep(frame);
                let elapsed = last.elapsed().as_secs_f64();
                last = Instant::now();
                let reports = runtime.advance(elapsed)?;
                if !observe(runtime, trace.as_mut(), reports, on_event)? {
                    return Ok(Ending::Stopped);
                }
                answer(director, runtime)?;
                if mode == Stop::UntilHalt && runtime.is_idle() {
                    return Ok(Ending::Halted);
                }
            }
        }
    }
}

fn service<B: Backend, P: RigPolicy>(
    director: &mut Option<Director>,
    runtime: &mut Runtime<B, P>,
    stop: &AtomicBool,
    sink: &mut Diagnostics,
) -> Result<Hold, Error> {
    match director {
        Some(director) => {
            director.drain(runtime).map_err(Error::DirectorWrite)?;
            director
                .hold(runtime, stop, sink)
                .map_err(Error::DirectorWrite)
        }
        None => Ok(Hold::Running),
    }
}

fn answer<B: Backend, P: RigPolicy>(
    director: &mut Option<Director>,
    runtime: &mut Runtime<B, P>,
) -> Result<(), Error> {
    match director {
        Some(director) => director
            .answer_outcomes(runtime)
            .map_err(Error::DirectorWrite),
        None => Ok(()),
    }
}

fn interrupted(stop: &AtomicBool) -> bool {
    stop.load(Ordering::SeqCst)
}

fn sleep_until(deadline: Instant) {
    let now = Instant::now();
    if deadline > now {
        thread::sleep(deadline - now);
    }
}

fn observe<B: Backend, P: RigPolicy>(
    runtime: &mut Runtime<B, P>,
    trace: Option<&mut Trace>,
    reports: Vec<Report>,
    on_event: &mut dyn FnMut(&Report),
) -> Result<bool, Error> {
    // The trace goes out first: the tick that faulted is the one a reader most
    // wants, and `report_faults` returns early on purpose.
    if let Some(trace) = trace {
        trace.drain(runtime.scheduler())?;
        if trace.is_broken() {
            return Ok(false);
        }
    }

    report_faults(runtime)?;
    for report in reports {
        if !report.is_silent() {
            on_event(&report);
        }
    }

    Ok(true)
}

fn report_faults<B: Backend, P: RigPolicy>(runtime: &mut Runtime<B, P>) -> Result<(), Error> {
    let faults = runtime.take_faults();
    if faults.is_empty() {
        return Ok(());
    }

    let mut diagnostics = Vec::with_capacity(faults.len());
    for record in faults {
        let pc = record.fault.pc();
        let mut diagnostic = Diagnostic::of(&record.fault).at(Anchor::new(
            record.action.clone(),
            Site::Instruction {
                pc: u32::try_from(pc).unwrap_or(u32::MAX),
            },
        ));
        if let Some(site) = record.site {
            diagnostic = diagnostic.label(
                site.resolve(&record.action),
                "the instruction came from here",
            );
        }
        diagnostics.push(diagnostic);
    }

    Err(Error::Faulted(diagnostics))
}
