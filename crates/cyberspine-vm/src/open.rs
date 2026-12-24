//! Turning the CLI's paths and specs into a live runtime.

use std::path::{Path, PathBuf};

use cyberspine_arbiter::ArbiterSpec;
use cyberspine_backend::BackendSpec;
use cyberspine_core::binfmt::load::VerifiedImage;
use cyberspine_runtime::io::read_image;
use cyberspine_runtime::{
    ActionDirectory, ActionResolver, Backend, Fallback, Log, Params, RigPolicy, Runtime,
    RuntimeConfig, Tape,
};

use crate::error::Error;
use crate::options::{Feature, OnInterrupt, Options};

/// Refuse an output path that is also an input, or another output.
pub(crate) fn guard_outputs(
    paths: &[PathBuf],
    options: &Options,
    body: Option<&BackendSpec>,
) -> Result<(), Error> {
    let outputs: Vec<&Path> = [
        options.decisions.as_deref(),
        options.record.as_deref(),
        options.trace.file(),
    ]
    .into_iter()
    .flatten()
    .collect();
    for (index, first) in outputs.iter().enumerate() {
        for second in &outputs[index + 1..] {
            if same_file(first, second) {
                return Err(Error::OutputConflict {
                    first: first.to_path_buf(),
                    second: second.to_path_buf(),
                });
            }
        }
    }

    let inputs = paths
        .iter()
        .map(PathBuf::as_path)
        .chain(options.replay.as_deref())
        .chain(options.replay_run.as_deref())
        .chain(body.and_then(BackendSpec::dylib_path))
        .chain(options.interrupt.as_ref().and_then(ArbiterSpec::dylib_path));
    for output in outputs {
        for input in inputs.clone() {
            if same_file(output, input) {
                return Err(Error::OutputOverwrite {
                    output: output.to_path_buf(),
                    input: input.to_path_buf(),
                });
            }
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
pub(crate) fn load_rest<B: Backend, P: RigPolicy>(
    runtime: &mut Runtime<B, P>,
    paths: &[PathBuf],
) -> Result<(), Error> {
    for path in paths {
        let image = read_image(path).map_err(|source| Error::Image {
            path: path.clone(),
            source,
        })?;
        runtime
            .load(
                image,
                path.display().to_string().into_boxed_str(),
                Params::default(),
            )
            .map_err(|source| Error::Load {
                path: path.clone(),
                source,
            })?;
    }
    Ok(())
}

/// Start the run from the first image, then load the rest.
pub(crate) fn open_run<B: Backend, P: RigPolicy>(
    body: B,
    first: &Path,
    image: VerifiedImage,
    rest: &[PathBuf],
    options: &Options,
) -> Result<Runtime<B, P>, Error> {
    let config = RuntimeConfig {
        resolver: open_actions(options)?,
        decisions: open_decisions(options)?,
        tape: open_tape(options, &image),
        fallback: fallback(options.on_interrupt),
        params: options.params.clone(),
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

/// What the VM answers when the arbiter itself cannot.
fn fallback(policy: OnInterrupt) -> Fallback {
    match policy {
        OnInterrupt::Stop => Fallback::Stop,
        OnInterrupt::Continue => Fallback::Continue,
    }
}

pub(crate) fn open_external(spec: &BackendSpec) -> Result<Box<dyn Backend>, Error> {
    match spec {
        BackendSpec::Dylib(_) => require(Feature::Dylib)?,
        BackendSpec::Rpc(_) => require(Feature::Rpc)?,
    }
    Ok(spec.open()?)
}

pub(crate) fn require(feature: Feature) -> Result<(), Error> {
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

/// The config a replay starts with: the recorded inputs, no tape of its own.
pub(crate) fn replay_config(options: &Options, params: Params) -> Result<RuntimeConfig, Error> {
    Ok(RuntimeConfig {
        resolver: open_actions(options)?,
        decisions: open_decisions(options)?,
        tape: None,
        fallback: fallback(options.on_interrupt),
        params,
    })
}

fn open_tape(options: &Options, image: &VerifiedImage) -> Option<Tape> {
    let path = options.record.as_deref()?;
    Some(Tape::new(
        path,
        image.header().hz.get(),
        image.header().rig,
        &options.params,
    ))
}
