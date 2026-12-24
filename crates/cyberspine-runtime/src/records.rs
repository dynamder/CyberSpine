//! The host's record of what is loaded, addressed both by `InstanceId` and by
//! the arbiter's `InstanceId`.

use std::path::Path;

use cyberspine_arbiter::{Completion, Operation, TicketId};
use cyberspine_core::binfmt::DebugInfo;
use cyberspine_core::binfmt::load::VerifiedImage;
use cyberspine_core::rig::Fingerprint;
use cyberspine_diag::{Anchor, Site};

use crate::decisions::{Log, LogError, Record};
use crate::scheduler::SourceSite;
use cyberspine_core::exec::InstanceId;

/// One loaded instance. The arbiter never sees this type; it sees the
/// [`InstanceView`] built from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    pub id: InstanceId,
    pub layer: u16,
    pub action: Box<str>,
    hash: [u8; 32],
    /// The image's debug segment, when it is a debug build (`docs/asm.md` §8).
    /// Kept beside the instance because the image itself lives in the session,
    /// which is where the host cannot reach for a rendering-only lookup.
    debug: Option<DebugInfo>,
}

/// What the registry records about an image, read before the session consumes it.
///
/// The session owns the image once it is loaded, so its layer, hash and debug
/// segment are read here first; every path that loads an instance goes through
/// this one function.
#[derive(Debug, Clone)]
pub struct Identity {
    layer: u16,
    hash: [u8; 32],
    debug: Option<DebugInfo>,
}

impl Identity {
    pub fn of(image: &VerifiedImage) -> Self {
        Self {
            layer: image.header().layer,
            hash: image.content_hash(),
            debug: image.debug().cloned(),
        }
    }
}

/// Every instance this VM has loaded, in load order.
///
/// The handle an arbiter uses is the one it was given in `InterruptEvent`;
/// this table is the only place that maps it back to the scheduler's id.
#[derive(Debug, Clone)]
pub struct LoadLedger {
    names: Vec<String>,
    rig: Fingerprint,
    instances: Vec<Loaded>,
}

impl LoadLedger {
    pub fn new(image: &VerifiedImage) -> Self {
        Self {
            names: image
                .muscles()
                .iter()
                .map(|muscle| image.name(muscle.name).to_owned())
                .collect(),
            rig: image.header().rig,
            instances: Vec::new(),
        }
    }

    /// The muscle names, in the image's order, for the host's trace.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    pub fn rig(&self) -> Fingerprint {
        self.rig
    }

    /// The instances a run summary prints.
    pub fn loaded(&self) -> &[Loaded] {
        &self.instances
    }

    pub fn push(&mut self, id: InstanceId, identity: Identity, action: Box<str>) {
        self.instances.push(Loaded {
            id,
            layer: identity.layer,
            action,
            hash: identity.hash,
            debug: identity.debug,
        });
    }

    /// The debug segment of the instance's image, when it has one.
    pub fn debug_of(&self, id: InstanceId) -> Option<&DebugInfo> {
        self.loaded_by_id(id)
            .and_then(|loaded| loaded.debug.as_ref())
    }

    pub(crate) fn loaded_by_id(&self, id: InstanceId) -> Option<&Loaded> {
        self.instances.iter().find(|loaded| loaded.id == id)
    }

    /// The image path the instance was loaded from, as the user spelled it.
    pub fn action_of(&self, id: InstanceId) -> Option<&str> {
        self.loaded_by_id(id).map(|loaded| &*loaded.action)
    }

    /// Where instruction `pc` of `id` came from, when the image is a debug build
    /// that covers it.
    ///
    /// This is the only place a `pc` becomes a source position: the debug segment
    /// stores the source path relative to the image, so resolving it — not just
    /// printing it — belongs where the image path is known.
    pub fn source_of(&self, id: InstanceId, pc: usize) -> Option<Anchor> {
        let loaded = self.loaded_by_id(id)?;
        let debug = loaded.debug.as_ref()?;
        let line = debug.line(pc)?;
        Some(
            SourceSite {
                source: debug.source().into(),
                line: line.line,
                column: u32::from(line.column),
            }
            .resolve(&loaded.action),
        )
    }
}

impl SourceSite {
    /// The source path a debug segment records is relative to the image's
    /// directory; a reader needs a path it can open from where it is.
    pub fn resolve(&self, action: &str) -> Anchor {
        Anchor::new(
            resolve_debug_path(action, &self.source),
            Site::Source {
                line: self.line,
                column: self.column,
            },
        )
    }
}

/// The source path a debug segment records is relative to the image's
/// directory; a reader needs a path it can open from where it is.
fn resolve_debug_path(image: &str, source: &str) -> Box<str> {
    let image = Path::new(image);
    match image.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => {
            dir.join(source).display().to_string().into_boxed_str()
        }
        _ => source.into(),
    }
}

/// The load ledger plus the optional decision log.
///
/// Both are products of the run, so they are closed and flushed together.
pub struct Records {
    loads: LoadLedger,
    decisions: Option<Log>,
}

impl Records {
    pub(crate) fn new(image: &VerifiedImage, decisions: Option<Log>) -> Self {
        Self {
            loads: LoadLedger::new(image),
            decisions,
        }
    }

    pub fn loads(&self) -> &LoadLedger {
        &self.loads
    }

    pub(crate) fn push_load(&mut self, id: InstanceId, identity: Identity, action: Box<str>) {
        self.loads.push(id, identity, action);
    }

    pub(crate) fn write_decisions(&mut self, records: Vec<DecisionRecord>) -> Result<(), LogError> {
        let Some(log) = self.decisions.as_mut() else {
            return Ok(());
        };
        for record in records {
            log.write(&Record {
                ticket: record.ticket.get(),
                tick: record.tick,
                operations: record.operations,
                completion: record.completion,
                director: record.director,
            })?;
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<(), LogError> {
        match self.decisions {
            Some(log) => log.finish(),
            None => Ok(()),
        }
    }
}

/// One decision, as the log and the replay see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionRecord {
    pub ticket: TicketId,
    pub tick: u64,
    pub operations: Vec<Operation>,
    pub completion: Completion,
    /// Whether the director issued this ruling instead of an arbiter answering an interrupt.
    pub director: bool,
}
