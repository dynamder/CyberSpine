use std::path::PathBuf;

use cyberspine_backend::BackendSpec;
use cyberspine_diag::{Code, Diagnostic, Diagnostics};
use cyberspine_run_report::RunReport;
use cyberspine_runtime::io::read_image;
use cyberspine_runtime::{Backend, Report, Strict};

use crate::error::Error;
use crate::linked::{LinkedBody, Notice};
use crate::open::{guard_outputs, open_external, open_run};
use crate::options::Options;
use crate::session::run_session;

const RT_DUMMY_BODY: Code = Code::new("rt.dummy-body");

/// Run the body linked into this binary.
pub fn run_linked<L: LinkedBody>(
    paths: &[PathBuf],
    options: &Options,
    sink: &mut Diagnostics,
    on_event: &mut dyn FnMut(&Report),
) -> (RunReport, Option<Error>) {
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
        Ok(runtime) => run_session(runtime, options, sink, on_event),
        Err(error) => failed(error),
    }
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
        Ok(runtime) => run_session(runtime, options, sink, on_event),
        Err(error) => failed(error),
    }
}

/// A run whose VM never existed: the report still describes the outcome.
fn failed(error: Error) -> (RunReport, Option<Error>) {
    (RunReport::empty(error.outcome()), Some(error))
}
