use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use cyberspine_arbiter::{
    Arbiter, ArbiterError, ArbiterSpec, Batch, Decision, InterruptEvent, NoticeSource, Operation,
    Ruling as ArbiterRuling,
};
use cyberspine_backend::BackendSpec;
use cyberspine_core::binfmt::load::VerifiedImage;
use cyberspine_diag::{Anchor, Code, Diagnostic, Diagnostics, Site, exit};
use cyberspine_run_report::{InstanceReport, Outcome, RunReport};
use cyberspine_runtime::io::{LoadFileError, read_image};
use cyberspine_runtime::{
    ActionDirectory, ActionError, ActionResolver, ArbiterSlot, Backend, BackendError, Fallback,
    LoadError, Log, LogError, Replay, Report, RigPolicy, Runtime, RuntimeConfig, RuntimeError,
    Strict, into_diagnostic,
};
use thiserror::Error;

use crate::linked::{LinkedBody, Notice};
use crate::trace::Trace;

/// When a run ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Ticks(u64),
    UntilHalt,
    Never,
}

/// How the virtual clock is advanced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    RealTime(Stop),
    UnpacedTicks(u64),
}

/// What the built-in arbiter does with an interrupt, and what the VM falls back
/// to when an external arbiter is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OnInterrupt {
    Stop,
    Continue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub mode: RunMode,
    pub trace: bool,
    pub quiet: bool,
    pub on_interrupt: OnInterrupt,
    /// An external arbiter; `None` selects the built-in single-round one.
    pub interrupt: Option<ArbiterSpec>,
    /// The directory an arbiter may `Load` from.
    pub actions: Option<PathBuf>,
    /// Replay a decision log instead of consulting an arbiter.
    pub replay: Option<PathBuf>,
    /// Record every applied ruling here.
    pub decisions: Option<PathBuf>,
}

/// A build capability an external backend or arbiter needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feature {
    Dylib,
    Rpc,
}

impl std::fmt::Display for Feature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Dylib => "dylib",
            Self::Rpc => "rpc",
        })
    }
}

impl Feature {
    fn action(self) -> &'static str {
        match self {
            Self::Dylib => "load a dynamic library",
            Self::Rpc => "connect to a remote body",
        }
    }
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("no image given")]
    NoImage,
    #[error("{path}: {source}")]
    Image {
        path: PathBuf,
        source: LoadFileError,
    },
    #[error("{path}: {source}")]
    Load { path: PathBuf, source: LoadError },
    #[error("the backend failed: {0}")]
    Backend(#[from] BackendError),
    #[error("the image faulted")]
    Faulted(Vec<Diagnostic>),
    #[error(
        "this `cyinevm` was built without the `{feature}` feature, so it cannot {action}\n\
         help: rebuild with `cargo build -p cyberspine-vm --features {feature}`"
    )]
    MissingFeature {
        feature: Feature,
        action: &'static str,
    },
    #[error("the trace could not be written: {0}")]
    Trace(#[from] io::Error),
    #[error("the interrupt handler could not be installed: {0}")]
    Signal(#[from] ctrlc::Error),
    #[error("the arbiter could not be installed: {0}")]
    Arbiter(#[from] ArbiterError),
    #[error("the action directory is unusable: {0}")]
    Actions(#[from] ActionError),
    /// The decision log could not be closed, on top of whatever the run did.
    #[error("{source}")]
    Decisions {
        #[source]
        source: LogError,
        run: Option<Box<Error>>,
    },
    #[error("{output} is also an input: writing it would truncate what this run reads")]
    OutputOverwrite { output: PathBuf, input: PathBuf },
}

// Exit classes: the input was rejected (3), the run ended abnormally (4), or the
// environment failed (5). `docs/diagnostics.md` §6.

impl From<LogError> for Error {
    fn from(source: LogError) -> Self {
        Self::Decisions { source, run: None }
    }
}

impl From<RuntimeError> for Error {
    fn from(source: RuntimeError) -> Self {
        match source {
            RuntimeError::Backend(error) => Self::Backend(error),
            RuntimeError::Decisions(error) => Self::from(error),
        }
    }
}

// Codes for the failures the runtime itself raises. A load failure is the
// loader's code, not one of these: `Error::Load` delegates in `diagnostics`.
const RT_DUMMY_BODY: Code = Code::new("rt.dummy-body");
const RT_NO_IMAGE: Code = Code::new("rt.no-image");
const RT_MISSING_FEATURE: Code = Code::new("rt.missing-feature");
const RT_TRACE: Code = Code::new("rt.trace-write");
const RT_SIGNAL: Code = Code::new("rt.signal");
const RT_ACTIONS: Code = Code::new("rt.actions");
const RT_DECISIONS: Code = Code::new("rt.decisions");
const RT_OUTPUT_OVERWRITE: Code = Code::new("rt.output-overwrite");

impl Error {
    /// How the CLI should exit for this failure.
    pub fn class(&self) -> u8 {
        match self {
            Self::NoImage | Self::Load { .. } | Self::OutputOverwrite { .. } => exit::REJECTED,
            Self::Image { source, .. } => match source {
                LoadFileError::Io { .. } => exit::ENVIRONMENT,
                LoadFileError::FileTooLarge { .. } | LoadFileError::Image(_) => exit::REJECTED,
            },
            Self::Faulted(_) => exit::FAULTED,
            _ => exit::ENVIRONMENT,
        }
    }

    /// The terminal outcome of a run that ended with this failure.
    pub fn outcome(&self) -> Outcome {
        if let Self::Decisions { run: Some(run), .. } = self {
            return run.outcome();
        }
        match self.class() {
            exit::REJECTED => Outcome::Rejected,
            exit::FAULTED => Outcome::Faulted,
            _ => Outcome::Environment,
        }
    }

    /// The failure as diagnostics.
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        match self {
            Self::Faulted(items) => items.clone(),
            Self::NoImage => vec![Diagnostic::error(RT_NO_IMAGE, "no image given")],
            Self::Image { path, source } => {
                vec![source.diagnostic(&path.display().to_string())]
            }
            Self::Load { path, source } => {
                vec![Diagnostic::of(source).at(Anchor::whole(path.display().to_string()))]
            }
            Self::Backend(error) => vec![Diagnostic::from(error.cause().clone())],
            Self::MissingFeature { feature, action } => vec![
                Diagnostic::error(
                    RT_MISSING_FEATURE,
                    format!("this `cyinevm` was built without the `{feature}` feature"),
                )
                .with_help(format!(
                    "rebuild with `cargo build -p cyberspine-vm --features {feature}` to {action}"
                )),
            ],
            Self::Trace(error) => vec![
                Diagnostic::error(RT_TRACE, error.to_string())
                    .note("the trace could not be written"),
            ],
            Self::Signal(error) => vec![Diagnostic::error(
                RT_SIGNAL,
                format!("the interrupt handler could not be installed: {error}"),
            )],
            Self::Arbiter(error) => vec![Diagnostic::from(error.cause().clone())],
            Self::Actions(error) => vec![Diagnostic::error(RT_ACTIONS, error.to_string())],
            Self::Decisions { source, run } => {
                let mut items = run
                    .as_ref()
                    .map(|run| run.diagnostics())
                    .unwrap_or_default();
                items.push(Diagnostic::error(RT_DECISIONS, source.to_string()));
                items
            }
            Self::OutputOverwrite { output, input } => vec![
                Diagnostic::error(
                    RT_OUTPUT_OVERWRITE,
                    format!("`{}` would be truncated", output.display()),
                )
                .at(Anchor::whole(output.display().to_string()))
                .with_help(format!(
                    "`{}` is read by this run; choose another output path",
                    input.display()
                )),
            ],
        }
    }
}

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

/// Refuse an output path that is also an input.
fn guard_outputs(
    paths: &[PathBuf],
    options: &Options,
    body: Option<&BackendSpec>,
) -> Result<(), Error> {
    let Some(output) = options.decisions.as_deref() else {
        return Ok(());
    };
    let inputs = paths
        .iter()
        .map(PathBuf::as_path)
        .chain(options.replay.as_deref())
        .chain(body.and_then(BackendSpec::dylib_path))
        .chain(options.interrupt.as_ref().and_then(ArbiterSpec::dylib_path));
    for input in inputs {
        if same_file(output, input) {
            return Err(Error::OutputOverwrite {
                output: output.to_path_buf(),
                input: input.to_path_buf(),
            });
        }
    }
    Ok(())
}

/// Whether two paths name the same file, whether or not either exists yet.
fn same_file(left: &std::path::Path, right: &std::path::Path) -> bool {
    if let (Some(left), Some(right)) = (path_identity(left), path_identity(right))
        && (left == right
            || cfg!(windows)
                && left
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&right.to_string_lossy()))
    {
        return true;
    }
    same_inode(left, right)
}

fn path_identity(path: &std::path::Path) -> Option<PathBuf> {
    let absolute = std::path::absolute(path).ok()?;
    if let Ok(canonical) = std::fs::canonicalize(&absolute) {
        return Some(canonical);
    }
    let parent = std::fs::canonicalize(absolute.parent()?).ok()?;
    Some(parent.join(absolute.file_name()?))
}

#[cfg(unix)]
fn same_inode(left: &std::path::Path, right: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(left), std::fs::metadata(right)) {
        (Ok(left), Ok(right)) => left.dev() == right.dev() && left.ino() == right.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_inode(_: &std::path::Path, _: &std::path::Path) -> bool {
    false
}

/// Load every image after the first one into the VM.
fn load_rest<B: Backend, P: RigPolicy>(
    runtime: &mut Runtime<B, P>,
    paths: &[PathBuf],
) -> Result<(), Error> {
    for path in paths {
        let image = read_image(path).map_err(|source| Error::Image {
            path: path.clone(),
            source,
        })?;
        runtime
            .load(image, path.display().to_string().into_boxed_str())
            .map_err(|source| Error::Load {
                path: path.clone(),
                source,
            })?;
    }
    Ok(())
}

/// Start the run from the first image, then load the rest.
fn open_run<B: Backend, P: RigPolicy>(
    body: B,
    first: &Path,
    image: VerifiedImage,
    rest: &[PathBuf],
    options: &Options,
) -> Result<Runtime<B, P>, Error> {
    let config = RuntimeConfig {
        resolver: open_actions(options)?,
        decisions: open_decisions(options)?,
        fallback: fallback(options.on_interrupt),
    };
    let (mut runtime, _) = Runtime::start(
        body,
        image,
        first.display().to_string().into_boxed_str(),
        config,
    )
    .map_err(|(_, source)| Error::Load {
        path: first.to_path_buf(),
        source,
    })?;
    load_rest(&mut runtime, rest)?;
    Ok(runtime)
}

fn open_external(spec: &BackendSpec) -> Result<Box<dyn Backend>, Error> {
    match spec {
        BackendSpec::Dylib(_) => require(Feature::Dylib)?,
        BackendSpec::Rpc(_) => require(Feature::Rpc)?,
    }
    Ok(spec.open()?)
}

fn require(feature: Feature) -> Result<(), Error> {
    let enabled = match feature {
        Feature::Dylib => cfg!(feature = "dylib"),
        Feature::Rpc => cfg!(feature = "rpc"),
    };
    if enabled {
        Ok(())
    } else {
        Err(Error::MissingFeature {
            feature,
            action: feature.action(),
        })
    }
}

/// Drive the VM, then describe what happened.
fn run_session<B: Backend, P: RigPolicy>(
    mut runtime: Runtime<B, P>,
    options: &Options,
    sink: &mut Diagnostics,
    on_event: &mut dyn FnMut(&Report),
) -> (RunReport, Option<Error>) {
    let result = run_loop(&mut runtime, options, sink, on_event);

    let outcome = match &result {
        Ok(ending) => match ending {
            Ending::Budget => Outcome::Budget,
            Ending::Halted => Outcome::Halted,
            Ending::Stopped => Outcome::Stopped,
        },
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
        Err(source) => (
            report,
            Some(Error::Decisions {
                source,
                run: result.err().map(Box::new),
            }),
        ),
    }
}

/// Why the loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// The tick budget ran out.
    Budget,
    /// Every instance halted, so `--until-halt` was satisfied.
    Halted,
    /// Ctrl-C, or the trace's reader closed the pipe: the configured end was
    /// not reached, and nothing about the run is wrong.
    Stopped,
}

fn run_loop<B: Backend, P: RigPolicy>(
    runtime: &mut Runtime<B, P>,
    options: &Options,
    sink: &mut Diagnostics,
    on_event: &mut dyn FnMut(&Report),
) -> Result<Ending, Error> {
    if !options.quiet {
        let shape = runtime.shape();
        eprintln!(
            "body: {} muscle(s), {} float sensor(s), {} integer sensor(s)",
            shape.muscles, shape.sensors_f, shape.sensors_i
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

    let mut trace = options
        .trace
        .then(|| Trace::new(runtime.records().loads().names()));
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
    let slot = open_arbiter(options)?;
    for notice in runtime.set_arbiter(slot) {
        sink.push(into_diagnostic(notice));
    }

    drive(runtime, options, &mut trace, on_event)
}

fn drive<B: Backend, P: RigPolicy>(
    runtime: &mut Runtime<B, P>,
    options: &Options,
    trace: &mut Option<Trace>,
    on_event: &mut dyn FnMut(&Report),
) -> Result<Ending, Error> {
    let stop = Arc::new(AtomicBool::new(false));
    ctrlc::set_handler({
        let stop = Arc::clone(&stop);
        move || stop.store(true, Ordering::SeqCst)
    })?;

    match options.mode {
        RunMode::UnpacedTicks(ticks) => {
            for _ in 0..ticks {
                if interrupted(&stop) {
                    return Ok(Ending::Stopped);
                }
                let reports = runtime.tick()?;
                if !observe(runtime, trace.as_mut(), reports, on_event)? {
                    return Ok(Ending::Stopped);
                }
            }
            Ok(Ending::Budget)
        }
        RunMode::RealTime(Stop::Ticks(ticks)) => {
            let frame = Duration::from_secs_f32(runtime.dt());
            let mut deadline = Instant::now();
            for _ in 0..ticks {
                if interrupted(&stop) {
                    return Ok(Ending::Stopped);
                }
                deadline += frame;
                sleep_until(deadline);
                let reports = runtime.tick()?;
                if !observe(runtime, trace.as_mut(), reports, on_event)? {
                    return Ok(Ending::Stopped);
                }
            }
            Ok(Ending::Budget)
        }
        RunMode::RealTime(mode) => {
            let frame = Duration::from_secs_f32(runtime.dt());
            let mut last = Instant::now();
            loop {
                if interrupted(&stop) {
                    return Ok(Ending::Stopped);
                }
                thread::sleep(frame);
                let elapsed = last.elapsed().as_secs_f64();
                last = Instant::now();
                let reports = runtime.advance(elapsed)?;
                if !observe(runtime, trace.as_mut(), reports, on_event)? {
                    return Ok(Ending::Stopped);
                }
                if mode == Stop::UntilHalt && runtime.is_idle() {
                    return Ok(Ending::Halted);
                }
            }
        }
    }
}

fn interrupted(stop: &AtomicBool) -> bool {
    stop.load(Ordering::SeqCst)
}

/// The arbiter this run will consult.
fn open_arbiter(options: &Options) -> Result<ArbiterSlot, Error> {
    if let Some(path) = &options.replay {
        let replay = Replay::load(path)?;
        let notices: Box<dyn NoticeSource> = Box::new(replay.report());
        return Ok(ArbiterSlot {
            arbiter: Box::new(replay),
            notices: Some(notices),
        });
    }
    match &options.interrupt {
        Some(spec) => Ok(ArbiterSlot {
            arbiter: spec.open()?,
            notices: None,
        }),
        None => Ok(ArbiterSlot {
            arbiter: Box::new(BuiltinArbiter::new(options.on_interrupt)),
            notices: None,
        }),
    }
}

fn open_actions(options: &Options) -> Result<Option<Box<dyn ActionResolver>>, Error> {
    match &options.actions {
        Some(root) => Ok(Some(Box::new(ActionDirectory::open(root)?))),
        None => Ok(None),
    }
}

fn open_decisions(options: &Options) -> Result<Option<Log>, Error> {
    match &options.decisions {
        Some(path) => Ok(Some(Log::create(path)?)),
        None => Ok(None),
    }
}

/// What the VM answers when the arbiter itself cannot.
fn fallback(policy: OnInterrupt) -> Fallback {
    match policy {
        OnInterrupt::Stop => Fallback::Stop,
        OnInterrupt::Continue => Fallback::Continue,
    }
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

/// The built-in single-round arbiter: every interrupt is finished on the spot.
struct BuiltinArbiter {
    stop: bool,
    queue: Vec<Decision>,
}

impl BuiltinArbiter {
    fn new(policy: OnInterrupt) -> Self {
        Self {
            stop: policy == OnInterrupt::Stop,
            queue: Vec::new(),
        }
    }
}

impl Arbiter for BuiltinArbiter {
    fn deliver(&mut self, event: InterruptEvent) {
        let operations = if self.stop {
            vec![Operation::Stop {
                instance: event.instance,
            }]
        } else {
            Vec::new()
        };
        self.queue.push(Decision {
            ticket: event.ticket,
            ruling: ArbiterRuling::finished(operations),
        });
    }

    fn take(&mut self, _now: u64) -> Batch {
        Batch {
            decisions: core::mem::take(&mut self.queue),
            ..Batch::default()
        }
    }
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
