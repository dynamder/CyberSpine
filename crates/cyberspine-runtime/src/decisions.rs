//! Recording and replaying the ruling stream.
//!
//! The record is the VM's external input: for every round the host applied, the
//! ticket it answered, the tick it applied it at, the [`Operation`]s the round
//! carried and its [`Completion`]. `source` and `note` are deliberately absent —
//! who adjudicated is observability, not replay input.
//!
//! JSON Lines, one ruling per line, in the order the host applied them.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use cyberspine_arbiter::{
    Arbiter, Batch, Completion, Decision, InterruptEvent, Notice, NoticeSource, Operation, Ruling,
    TicketId,
};
use cyberspine_diag::Code;
use serde::{Deserialize, Serialize};

/// One applied round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub ticket: u64,
    pub tick: u64,
    #[serde(default)]
    pub operations: Vec<Operation>,
    pub completion: Completion,
    /// Set when the director issued this ruling rather than an arbiter answering
    /// an interrupt; absent in older tapes and logs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub director: bool,
}

impl Record {
    pub fn new(ticket: TicketId, tick: u64, ruling: &Ruling) -> Self {
        Self {
            ticket: ticket.get(),
            tick,
            operations: ruling.operations.clone(),
            completion: ruling.completion,
            director: false,
        }
    }
}

/// A decision log being written.
pub struct Log {
    path: PathBuf,
    out: BufWriter<File>,
}

/// A ruling as one line of the log, tagged so a reader can tell the streams
/// apart when they share a file with other records.
#[derive(Serialize)]
struct Tagged<'a> {
    kind: &'static str,
    #[serde(flatten)]
    record: &'a Record,
}

impl Log {
    pub fn create(path: &Path) -> Result<Self, LogError> {
        let file = File::create(path).map_err(|source| LogError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(Self {
            path: path.to_path_buf(),
            out: BufWriter::new(file),
        })
    }

    pub fn write(&mut self, record: &Record) -> Result<(), LogError> {
        let line = Tagged {
            kind: "ruling",
            record,
        };
        serde_json::to_writer(&mut self.out, &line).map_err(|source| LogError::Encode {
            path: self.path.clone(),
            source,
        })?;
        writeln!(self.out).map_err(|source| LogError::Io {
            path: self.path.clone(),
            source,
        })
    }

    /// Flush what was written and close the file.
    ///
    /// A `BufWriter` flushed in `Drop` cannot report a full disk, so the run
    /// ends its log explicitly: a write that only happened at process exit
    /// would otherwise be lost without a diagnostic.
    pub fn finish(self) -> Result<(), LogError> {
        finish_writer(self.out, &self.path)
    }
}

fn finish_writer<W: Write>(mut out: BufWriter<W>, path: &Path) -> Result<(), LogError> {
    out.flush().map_err(|source| LogError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    out.into_inner().map(|_| ()).map_err(|error| LogError::Io {
        path: path.to_path_buf(),
        source: error.into_error(),
    })
}

/// An arbiter that answers from a recorded stream.
///
/// A recorded round is released only when the host's clock has reached the tick
/// it was applied at, so a round that originally landed later lands later again.
/// An event the recording never finishes is reported as abandoned: the replay
/// holds the whole script, so it knows no later round is coming and the host can
/// settle the ticket instead of waiting for it forever.
pub struct Replay {
    path: PathBuf,
    script: HashMap<u64, VecDeque<Record>>,
    /// Rulings that did not answer an interrupt, in the order they were applied.
    director: VecDeque<Record>,
    live: Vec<TicketId>,
    stats: Rc<ReplayStats>,
}

/// The counters a [`Replay`] and its [`ReplayReport`] share.
///
/// `total` is fixed at load; the other two move as the run goes. Cells rather
/// than plain fields because the report outlives the arbiter's box and has to
/// read the final values without owning the run.
#[derive(Debug, Default)]
struct ReplayStats {
    total: usize,
    applied: Cell<usize>,
    orphans: Cell<usize>,
}

impl Replay {
    /// Answer from rulings that were already read, as a tape's are.
    pub fn from_records(path: &Path, records: Vec<Record>) -> Self {
        let mut script: HashMap<u64, VecDeque<Record>> = HashMap::new();
        let mut director = VecDeque::new();
        let total = records.len();
        for record in records {
            if record.director {
                director.push_back(record);
            } else {
                script.entry(record.ticket).or_default().push_back(record);
            }
        }
        Self {
            path: path.to_path_buf(),
            script,
            director,
            live: Vec::new(),
            stats: Rc::new(ReplayStats {
                total,
                ..ReplayStats::default()
            }),
        }
    }

    pub fn load(path: &Path) -> Result<Self, LogError> {
        let file = File::open(path).map_err(|source| LogError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let reader = BufReader::new(file);

        let mut script: HashMap<u64, VecDeque<Record>> = HashMap::new();
        let mut director = VecDeque::new();
        let mut total = 0usize;
        for (index, line) in reader.lines().enumerate() {
            let line = line.map_err(|source| LogError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            if line.trim().is_empty() {
                continue;
            }
            let record: Record =
                serde_json::from_str(&line).map_err(|source| LogError::Decode {
                    path: path.to_path_buf(),
                    line: index + 1,
                    source,
                })?;
            total += 1;
            if record.director {
                director.push_back(record);
            } else {
                script.entry(record.ticket).or_default().push_back(record);
            }
        }

        Ok(Self {
            path: path.to_path_buf(),
            script,
            director,
            live: Vec::new(),
            stats: Rc::new(ReplayStats {
                total,
                ..ReplayStats::default()
            }),
        })
    }

    /// Rounds in the file that this run never reached.
    pub fn unused(&self) -> usize {
        self.stats.total - self.stats.applied.get()
    }

    /// Interrupts this run raised that the file says nothing about.
    pub fn orphans(&self) -> usize {
        self.stats.orphans.get()
    }

    /// A handle that can report what this replay did, after it is boxed away.
    pub fn report(&self) -> ReplayReport {
        ReplayReport {
            path: self.path.clone(),
            stats: Rc::clone(&self.stats),
            drained: Cell::new(false),
        }
    }
}

impl Arbiter for Replay {
    fn deliver(&mut self, event: InterruptEvent) {
        if !self.script.contains_key(&event.ticket.get()) {
            self.stats.orphans.set(self.stats.orphans.get() + 1);
        }
        self.live.push(event.ticket);
    }

    fn take(&mut self, now: u64) -> Batch {
        let mut decisions = Vec::new();
        let mut abandoned = Vec::new();
        let mut settled = Vec::new();

        // Director rulings are applied before the arbiter's batch in the tick
        // that recorded them; releasing them first keeps that order.
        while let Some(record) = self.director.pop_front() {
            if record.tick > now {
                self.director.push_front(record);
                break;
            }
            self.stats.applied.set(self.stats.applied.get() + 1);
            decisions.push(Decision {
                ticket: crate::arbitration::director_record_ticket(record.ticket),
                ruling: Ruling {
                    source: "director".into(),
                    note: Box::default(),
                    operations: record.operations,
                    completion: record.completion,
                },
            });
        }

        for ticket in &self.live {
            let Some(rounds) = self.script.get_mut(&ticket.get()) else {
                abandoned.push(*ticket);
                settled.push(*ticket);
                continue;
            };
            let mut finished = false;
            while let Some(record) = rounds.front() {
                if record.tick > now {
                    break;
                }
                let record = rounds.pop_front().expect("a front exists");
                self.stats.applied.set(self.stats.applied.get() + 1);
                let done = matches!(record.completion, Completion::Finished);
                decisions.push(Decision {
                    ticket: *ticket,
                    ruling: Ruling {
                        source: "replay".into(),
                        note: Box::default(),
                        operations: record.operations,
                        completion: record.completion,
                    },
                });
                if done {
                    finished = true;
                    break;
                }
            }
            if finished {
                settled.push(*ticket);
            } else if rounds.is_empty() {
                abandoned.push(*ticket);
                settled.push(*ticket);
            }
        }

        self.live.retain(|ticket| !settled.contains(ticket));
        Batch {
            decisions,
            abandoned,
            ..Batch::default()
        }
    }
}

/// What a replay has to say once the run is over.
///
/// It holds a shared view of the counters, not the arbiter: the arbiter is gone
/// by then, and a notice is a fact about the run, not a method on the thing that
/// produced it.
pub struct ReplayReport {
    path: PathBuf,
    stats: Rc<ReplayStats>,
    drained: Cell<bool>,
}

pub const REPLAY_UNUSED: Code = Code::new("rt.replay-unused");
pub const REPLAY_ORPHAN: Code = Code::new("rt.replay-orphan");
pub const REPLAY_FAILED: Code = Code::new("rt.replay-failed");

impl NoticeSource for ReplayReport {
    fn take_notices(&mut self) -> Vec<Notice> {
        if self.drained.replace(true) {
            return Vec::new();
        }

        let artifact = self.path.display().to_string();
        let mut notices = Vec::new();

        let unused = self.stats.total - self.stats.applied.get();
        if unused > 0 {
            notices.push(
                Notice::new(
                    REPLAY_UNUSED,
                    format!("{unused} recorded round(s) were never applied"),
                )
                .with_help(
                    "the run diverged from the recording: the same action against the same body \
                     should reproduce it",
                )
                .about(artifact.clone()),
            );
        }

        let orphans = self.stats.orphans.get();
        if orphans > 0 {
            notices.push(
                Notice::new(
                    REPLAY_ORPHAN,
                    format!("{orphans} interrupt(s) had no record"),
                )
                .with_help("the recording was made from a different run, or the body changed")
                .about(artifact),
            );
        }

        notices
    }
}

/// Why a decision log could not be written or read.
#[derive(Debug, thiserror::Error)]
pub enum LogError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{path}: the record does not encode: {source}")]
    Encode {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("{path}: line {line} is not a decision record: {source}")]
    Decode {
        path: PathBuf,
        line: usize,
        #[source]
        source: serde_json::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use cyberspine_arbiter::Params;

    #[test]
    fn a_load_record_keeps_its_bindings() {
        let record = Record::new(
            TicketId::new(1),
            4,
            &Ruling {
                source: "test".into(),
                note: Box::default(),
                operations: vec![Operation::load_with(
                    "use.csa",
                    Params::from_iter([("item", "sword")]),
                )],
                completion: Completion::Finished,
            },
        );
        let json = serde_json::to_string(&record).expect("the record encodes");
        assert_eq!(
            json,
            r#"{"ticket":1,"tick":4,"operations":[{"load":{"action":"use.csa","params":{"item":"sword"}}}],"completion":"finished"}"#
        );
        assert_eq!(
            serde_json::from_str::<Record>(&json).expect("it reads back"),
            record
        );
    }

    #[test]
    fn a_recording_from_before_load_bindings_still_replays() {
        let line = r#"{"ticket":1,"tick":4,"operations":[{"load":{"action":"use.csa"}}],"completion":"finished"}"#;
        let record: Record = serde_json::from_str(line).expect("a v2 recording still replays");
        assert_eq!(record.operations, vec![Operation::load("use.csa")]);
    }

    #[test]
    fn a_written_ruling_names_its_kind() {
        let root = scratch("kind");
        let path = root.join("run.jsonl");
        let mut log = Log::create(&path).expect("the log is created");
        log.write(&Record::new(
            TicketId::new(2),
            5,
            &ruling(Completion::Unfinished),
        ))
        .expect("the round is written");
        log.finish().expect("the log closes");

        let text = std::fs::read_to_string(&path).expect("the log reads");
        assert!(text.starts_with(r#"{"kind":"ruling","ticket":2"#), "{text}");

        let record: Record =
            serde_json::from_str(text.trim()).expect("a tagged ruling still reads as a record");
        assert_eq!(record.ticket, 2);
        assert_eq!(record.tick, 5);
    }

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("csp-log-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("the scratch directory is created");
        root
    }

    fn event(seq: u64) -> InterruptEvent {
        InterruptEvent {
            ticket: TicketId::new(seq),
            instance: cyberspine_arbiter::InstanceId::new(0),
            pc: 0,
            tick: 0,
            format: "x".into(),
            reason: "x".into(),
            action: "a.csp".into(),
            instances: Vec::new(),
            actions: Vec::new(),
            image_hash: [0; 32],
            sensors: cyberspine_arbiter::Sensors::default(),
        }
    }

    fn ruling(completion: Completion) -> Ruling {
        Ruling {
            source: "test".into(),
            note: "noise".into(),
            operations: Vec::new(),
            completion,
        }
    }

    #[test]
    fn a_written_log_reads_back_as_the_same_stream() {
        let root = scratch("roundtrip");
        let path = root.join("run.jsonl");

        let mut log = Log::create(&path).expect("the log is created");
        log.write(&Record::new(
            TicketId::new(3),
            5,
            &ruling(Completion::Unfinished),
        ))
        .expect("the round is written");
        log.write(&Record::new(
            TicketId::new(3),
            9,
            &ruling(Completion::Finished),
        ))
        .expect("the round is written");
        drop(log);

        let mut replay = Replay::load(&path).expect("the log is read");
        replay.deliver(event(3));

        let early = replay.take(4);
        assert!(early.decisions.is_empty(), "a later round is not released");
        assert_eq!(replay.unused(), 2);

        let first = replay.take(5);
        assert_eq!(first.decisions.len(), 1);
        assert!(matches!(
            first.decisions[0].ruling.completion,
            Completion::Unfinished
        ));

        let second = replay.take(9);
        assert_eq!(second.decisions.len(), 1);
        assert!(matches!(
            second.decisions[0].ruling.completion,
            Completion::Finished
        ));
        assert_eq!(replay.unused(), 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unrecorded_interrupt_is_abandoned_rather_than_answered() {
        let root = scratch("orphan");
        let path = root.join("run.jsonl");
        Log::create(&path).expect("the log is created");

        let mut replay = Replay::load(&path).expect("the log is read");
        replay.deliver(event(7));

        let batch = replay.take(100);
        assert!(
            batch.decisions.is_empty(),
            "the replay cannot invent a ruling"
        );
        assert_eq!(
            batch.abandoned,
            vec![TicketId::new(7)],
            "but it knows no round is coming, so the host can settle the ticket"
        );
        assert_eq!(replay.orphans(), 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_recording_that_ends_mid_event_abandons_it() {
        let root = scratch("orphan-unfinished");
        let path = root.join("run.jsonl");
        let mut log = Log::create(&path).expect("the log is created");
        log.write(&Record::new(
            TicketId::new(2),
            0,
            &ruling(Completion::Unfinished),
        ))
        .expect("the round is written");
        drop(log);

        let mut replay = Replay::load(&path).expect("the log is read");
        replay.deliver(event(2));

        let first = replay.take(0);
        assert_eq!(first.decisions.len(), 1, "the recorded round is released");
        assert_eq!(
            first.abandoned,
            vec![TicketId::new(2)],
            "the script ends without a verdict, so no later round can arrive"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_short_replay_reports_the_rounds_it_never_applied() {
        let root = scratch("notices-unused");
        let path = root.join("run.jsonl");
        let mut log = Log::create(&path).expect("the log is created");
        log.write(&Record::new(
            TicketId::new(1),
            0,
            &ruling(Completion::Finished),
        ))
        .expect("the round is written");
        drop(log);

        let replay = Replay::load(&path).expect("the log is read");
        let mut report = replay.report();

        let notices = report.take_notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].cause.code.as_str(), "rt.replay-unused");
        assert_eq!(
            notices[0].artifact.as_deref(),
            Some(path.display().to_string().as_str())
        );
        assert!(report.take_notices().is_empty(), "the source drains");

        let _ = std::fs::remove_dir_all(&root);
    }

    struct Full;

    impl Write for Full {
        fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("the writer is full"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("the writer is full"))
        }
    }

    #[test]
    fn a_flush_failure_names_the_log_path() {
        let path = Path::new("run.jsonl");
        let error =
            super::finish_writer(BufWriter::new(Full), path).expect_err("the writer is full");
        assert!(error.to_string().contains("run.jsonl"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_device_fails_when_the_log_is_finished() {
        let mut log = Log::create(Path::new("/dev/full")).expect("/dev/full opens");
        log.write(&Record::new(
            TicketId::new(0),
            0,
            &ruling(Completion::Finished),
        ))
        .expect("the record fits the buffer");
        let error = log.finish().expect_err("the device is full");
        assert!(error.to_string().contains("/dev/full"), "{error}");
    }

    #[test]
    fn an_unrecorded_interrupt_is_a_notice() {
        let root = scratch("notices-orphan");
        let path = root.join("run.jsonl");
        Log::create(&path).expect("the log is created");

        let mut replay = Replay::load(&path).expect("the log is read");
        let mut report = replay.report();
        replay.deliver(event(7));

        let notices = report.take_notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].cause.code.as_str(), "rt.replay-orphan");
        assert!(notices[0].cause.help.is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    fn director_record(ticket: u64, tick: u64, action: &str) -> Record {
        Record {
            ticket,
            tick,
            operations: vec![Operation::load(action.to_owned())],
            completion: Completion::Finished,
            director: true,
        }
    }

    #[test]
    fn a_director_record_carries_its_marker_and_plain_records_stay_identical() {
        let record = director_record(9, 4, "next.csp");
        let json = serde_json::to_string(&record).expect("the record encodes");
        assert_eq!(
            json,
            r#"{"ticket":9,"tick":4,"operations":[{"load":{"action":"next.csp"}}],"completion":"finished","director":true}"#
        );
        assert_eq!(
            serde_json::from_str::<Record>(&json).expect("it reads back"),
            record
        );

        let plain = Record::new(TicketId::new(1), 4, &ruling(Completion::Finished));
        let plain_json = serde_json::to_string(&plain).expect("the record encodes");
        assert!(!plain_json.contains("director"), "{plain_json}");
        let old: Record = serde_json::from_str(
            r#"{"ticket":1,"tick":4,"operations":[{"load":{"action":"use.csa"}}],"completion":"finished"}"#,
        )
        .expect("an older record still reads");
        assert!(!old.director);
    }

    #[test]
    fn a_replay_releases_director_records_by_tick_before_the_same_ticks_arbiter() {
        let path = Path::new("run.jsonl");
        let mut replay = Replay::from_records(
            path,
            vec![
                director_record(crate::arbitration::DIRECTOR_TICKET | 1, 2, "next.csp"),
                Record {
                    ticket: 0,
                    tick: 2,
                    operations: vec![Operation::load("later.csp")],
                    completion: Completion::Finished,
                    director: false,
                },
            ],
        );
        let mut report = replay.report();
        assert!(replay.take(1).decisions.is_empty(), "a later tick waits");

        replay.deliver(event(0));
        let batch = replay.take(2);
        let tickets: Vec<u64> = batch
            .decisions
            .iter()
            .map(|decision| decision.ticket.get())
            .collect();
        assert_eq!(
            tickets,
            vec![crate::arbitration::DIRECTOR_TICKET | 1, 0],
            "the director ruling is released first"
        );
        assert_eq!(replay.unused(), 0);
        assert_eq!(replay.orphans(), 0);
        assert!(report.take_notices().is_empty());
    }
}
