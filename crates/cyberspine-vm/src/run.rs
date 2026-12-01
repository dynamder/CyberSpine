use std::path::PathBuf;

use cyberspine_backend::BackendSpec;
use cyberspine_diag::{Code, Diagnostic, Diagnostics};
use cyberspine_run_report::RunReport;
use cyberspine_runtime::io::read_image;
use cyberspine_runtime::{
    ArbiterSlot, Backend, Replay, ReplayBody, Report, Runtime, ShapeOnly, Strict, Tape, vocabulary,
};

use crate::error::Error;
use crate::linked::{LinkedBody, Notice};
use crate::open::{guard_outputs, load_rest, open_external, open_run, replay_config};
use crate::options::{Options, RunMode};
use crate::session::run_session;

const RT_DUMMY_BODY: Code = Code::new("rt.dummy-body");

/// Run the body linked into this binary.
pub fn run_linked<L: LinkedBody>(
    paths: &[PathBuf],
    options: &Options,
    sink: &mut Diagnostics,
    on_event: &mut dyn FnMut(&Report),
) -> (RunReport, Option<Error>) {
    if options.replay_run.is_some() {
        return run_replay(paths, options, sink, on_event);
    }

    if let Notice::Warn(text) = L::NOTICE {
        sink.push(Diagnostic::warning(RT_DUMMY_BODY, text));
    }

    let opened: Result<_, Error> = (|| {
        guard_outputs(paths, options, None)?;
        let (first, rest) = paths.split_first().ok_or(Error::NoImage)?;
        let image = read_image(first).map_err(|source| Error::Image {
            path: first.clone(),
            source,
        })?;
        let body = L::open(&image)?;
        open_run::<L::Body, L::Policy>(body, first, image, rest, options)
    })();

    match opened {
        Ok(runtime) => run_session(runtime, options, sink, on_event, None),
        Err(error) => failed(error),
    }
}

/// Run a recording back: the tape supplies the readings and the rulings, and no
/// body is driven at all.
fn run_replay(
    paths: &[PathBuf],
    options: &Options,
    sink: &mut Diagnostics,
    on_event: &mut dyn FnMut(&Report),
) -> (RunReport, Option<Error>) {
    let opened = guard_outputs(paths, options, None).and_then(|()| open_replay(paths, options));
    match opened {
        Ok((runtime, replay, slot)) => run_session(runtime, &replay, sink, on_event, Some(slot)),
        Err(error) => failed(error),
    }
}

fn open_replay(
    paths: &[PathBuf],
    options: &Options,
) -> Result<(Runtime<ReplayBody, ShapeOnly>, Options, ArbiterSlot), Error> {
    let path = options
        .replay_run
        .as_deref()
        .expect("the replay path names a tape");
    let tape = Tape::open(path).map_err(Error::Tape)?;

    let (first, rest) = paths.split_first().ok_or(Error::NoImage)?;
    let image = read_image(first).map_err(|source| Error::Image {
        path: first.clone(),
        source,
    })?;
    if tape.rig() != image.header().rig.to_string() {
        return Err(Error::ReplayMismatch {
            what: "rig",
            recorded: tape.rig().to_owned(),
            image: image.header().rig.to_string(),
        });
    }
    if tape.hz() != image.header().hz.get() {
        return Err(Error::ReplayMismatch {
            what: "clock",
            recorded: format!("{} Hz", tape.hz()),
            image: format!("{} Hz", image.header().hz.get()),
        });
    }

    let vocabulary = vocabulary(&image);
    tape.check(&vocabulary).map_err(Error::Tape)?;
    let ticks = tape.ticks();
    let vars = tape.vars().clone();
    let (sensors, rulings) = tape.into_parts();
    let body = ReplayBody::new(&vocabulary, sensors);

    let config = replay_config(options, vars.clone())?;
    let (mut runtime, _) = Runtime::<ReplayBody, ShapeOnly>::start(
        body,
        image,
        first.display().to_string().into_boxed_str(),
        config,
    )
    .map_err(|(_, source)| Error::Load {
        path: first.clone(),
        source,
    })?;
    load_rest(&mut runtime, rest)?;

    let replay = Replay::from_records(path, rulings);
    let notices = replay.report();
    let slot = ArbiterSlot {
        arbiter: Box::new(replay),
        notices: Some(Box::new(notices)),
    };

    let mut replay_options = options.clone();
    replay_options.mode = RunMode::UnpacedTicks(ticks);
    replay_options.params = vars;
    Ok((runtime, replay_options, slot))
}

/// Run a body named by an external spec.
pub fn run_external(
    spec: &BackendSpec,
    paths: &[PathBuf],
    options: &Options,
    sink: &mut Diagnostics,
    on_event: &mut dyn FnMut(&Report),
) -> (RunReport, Option<Error>) {
    let opened: Result<_, Error> = (|| {
        guard_outputs(paths, options, Some(spec))?;
        let body = open_external(spec)?;
        let (first, rest) = paths.split_first().ok_or(Error::NoImage)?;
        let image = read_image(first).map_err(|source| Error::Image {
            path: first.clone(),
            source,
        })?;
        open_run::<Box<dyn Backend>, Strict>(body, first, image, rest, options)
    })();

    match opened {
        Ok(runtime) => run_session(runtime, options, sink, on_event, None),
        Err(error) => failed(error),
    }
}

/// A run whose VM never existed: the report still describes the outcome.
fn failed(error: Error) -> (RunReport, Option<Error>) {
    (RunReport::empty(error.outcome()), Some(error))
}
