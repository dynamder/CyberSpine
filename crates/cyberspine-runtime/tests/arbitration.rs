//! The ticket contract around `Runtime`: stop, resume, replace and fallback.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use cyberspine_arbiter::{
    Arbiter, Batch, Completion, Decision, InstanceId, InterruptEvent, Notice, NoticeSource,
    Operation, Params, Ruling, TicketId,
};
use cyberspine_core::binfmt::image::VarFlags;
use cyberspine_core::binfmt::load::VerifiedImage;
use cyberspine_core::rig::{Fingerprint, Rig};
use cyberspine_diag::Code;
use cyberspine_runtime::decisions::REPLAY_FAILED;
use cyberspine_runtime::runtime::{DirectorCommand, DirectorOutcome};
use cyberspine_runtime::{
    ActionError, ActionResolver, ArbiterSlot, DummyBackend, LoadError, Log, Permissive, Record,
    Replay, Report, Runtime, RuntimeConfig, Strict, Tape,
};
use cyberspine_testkit::{
    action, fmovi, halt, intr, jump, name, reg, rig, rig_with, verified, yield_,
};

#[derive(Clone)]
enum Step {
    Unfinished(Vec<Operation>),
    Finished(Vec<Operation>),
    Abandon,
}

struct Script {
    rounds: VecDeque<Step>,
    live: Vec<(TicketId, InstanceId)>,
}

impl Script {
    fn new(rounds: Vec<Step>) -> Self {
        Self {
            rounds: rounds.into(),
            live: Vec::new(),
        }
    }
}

impl Arbiter for Script {
    fn deliver(&mut self, event: InterruptEvent) {
        self.live.push((event.ticket, event.instance));
    }

    fn take(&mut self, _now: u64) -> Batch {
        let mut decisions = Vec::new();
        let mut abandoned = Vec::new();
        let mut keep = Vec::new();
        let live = core::mem::take(&mut self.live);

        for (ticket, instance) in live {
            match self.rounds.pop_front() {
                Some(Step::Unfinished(operations)) => {
                    decisions.push(Decision {
                        ticket,
                        ruling: Ruling {
                            source: "script".into(),
                            note: "unfinished".into(),
                            operations,
                            completion: Completion::Unfinished,
                        },
                    });
                    keep.push((ticket, instance));
                }
                Some(Step::Finished(operations)) => decisions.push(Decision {
                    ticket,
                    ruling: Ruling {
                        source: "script".into(),
                        note: "finished".into(),
                        operations,
                        completion: Completion::Finished,
                    },
                }),
                Some(Step::Abandon) | None => abandoned.push(ticket),
            }
        }
        self.live = keep;

        Batch {
            decisions,
            abandoned,
            failure: None,
        }
    }
}

struct Silent;

impl Arbiter for Silent {
    fn deliver(&mut self, _event: InterruptEvent) {}

    fn take(&mut self, _now: u64) -> Batch {
        Batch::default()
    }
}

struct Capture(Rc<RefCell<Vec<InterruptEvent>>>);

impl Arbiter for Capture {
    fn deliver(&mut self, event: InterruptEvent) {
        self.0.borrow_mut().push(event);
    }

    fn take(&mut self, _now: u64) -> Batch {
        Batch::default()
    }
}

struct OneNotice(Option<Notice>);

impl NoticeSource for OneNotice {
    fn take_notices(&mut self) -> Vec<Notice> {
        self.0.take().into_iter().collect()
    }
}

struct Fixed(VerifiedImage);

impl ActionResolver for Fixed {
    fn actions(&self) -> Vec<Box<str>> {
        vec!["next.csp".into()]
    }

    fn resolve(&self, _action: &str) -> Result<VerifiedImage, ActionError> {
        Ok(self.0.clone())
    }
}

fn interrupting(rig: &Rig) -> VerifiedImage {
    let mut image = action(vec![intr(0), fmovi(1, 0.5), yield_(), jump(-3)], rig);
    image.push_reason("stop");
    verified(image)
}

fn next_image(rig: &Rig) -> VerifiedImage {
    verified(action(vec![halt()], rig))
}

fn slot_image(rig: &Rig, slot: i32) -> VerifiedImage {
    let mut image = action(vec![yield_(), jump(-2)], rig);
    image.push_var_i(&name("slot"), slot, VarFlags::defaulted_input());
    verified(image)
}

fn backend(rig: &Rig) -> DummyBackend {
    DummyBackend::new(rig.clone())
}

fn start(
    rig: &Rig,
    image: VerifiedImage,
    config: RuntimeConfig,
) -> (
    Runtime<DummyBackend, Strict>,
    cyberspine_runtime::InstanceId,
) {
    Runtime::start(backend(rig), image, "first.csp".into(), config)
        .map_err(|(_, error)| error)
        .expect("the image fits the body")
}

#[test]
fn stop_in_an_unfinished_round_leaves_the_ticket_live() {
    let rig = rig(1);
    let config = RuntimeConfig {
        resolver: Some(Box::new(Fixed(next_image(&rig)))),
        ..RuntimeConfig::default()
    };
    let (mut runtime, id) = start(&rig, interrupting(&rig), config);
    runtime.set_arbiter(ArbiterSlot::new(Script::new(vec![
        Step::Unfinished(vec![Operation::Stop {
            instance: InstanceId::new(id.get()),
        }]),
        Step::Finished(vec![Operation::load("next.csp")]),
    ])));

    let first = runtime.tick().expect("the body cannot fail");
    assert!(runtime.instance(id).is_none(), "the stop removed the asker");
    assert_eq!(
        runtime.loaded().len(),
        1,
        "the stop is recorded, not erased"
    );

    let second = runtime.tick().expect("the body cannot fail");
    assert_eq!(runtime.loaded().len(), 2, "the later round still ran");
    assert!(
        second
            .iter()
            .any(|report| matches!(report, Report::Finished { .. })),
        "{second:#?}"
    );
    assert!(!first.is_empty());
}

#[test]
fn a_finished_round_resumes_the_parked_coroutine() {
    let rig = rig(1);
    let (mut runtime, id) = start(&rig, interrupting(&rig), RuntimeConfig::default());
    runtime.set_arbiter(ArbiterSlot::new(Script::new(vec![Step::Finished(
        Vec::new(),
    )])));

    runtime.tick().expect("the body cannot fail");
    runtime.tick().expect("the body cannot fail");

    assert_eq!(
        runtime
            .instance(id)
            .expect("still alive")
            .registers()
            .get_f(reg(1)),
        0.5,
        "the instruction after INTR ran"
    );
}

#[test]
fn a_finished_round_that_stops_the_asker_does_not_resume_it() {
    let rig = rig(1);
    let (mut runtime, id) = start(&rig, interrupting(&rig), RuntimeConfig::default());
    runtime.set_arbiter(ArbiterSlot::new(Script::new(vec![Step::Finished(vec![
        Operation::Stop {
            instance: InstanceId::new(id.get()),
        },
    ])])));

    runtime.tick().expect("the body cannot fail");
    assert!(runtime.instance(id).is_none());
}

#[test]
fn replacing_the_arbiter_redelivers_the_pending_ticket() {
    let rig = rig(1);
    let (mut runtime, id) = start(&rig, interrupting(&rig), RuntimeConfig::default());
    runtime.set_arbiter(ArbiterSlot::new(Silent));
    runtime.tick().expect("the body cannot fail");
    assert!(runtime.instance(id).is_some(), "nothing answered yet");

    runtime.set_arbiter(ArbiterSlot::new(Script::new(vec![Step::Finished(
        Vec::new(),
    )])));
    runtime.tick().expect("the body cannot fail");
    runtime.tick().expect("the body cannot fail");

    assert_eq!(
        runtime
            .instance(id)
            .expect("resumed")
            .registers()
            .get_f(reg(1)),
        0.5
    );
}

#[test]
fn an_abandoned_ticket_without_an_instance_does_not_panic() {
    let rig = rig(1);
    let (mut runtime, id) = start(&rig, interrupting(&rig), RuntimeConfig::default());
    runtime.set_arbiter(ArbiterSlot::new(Script::new(vec![
        Step::Unfinished(vec![Operation::Stop {
            instance: InstanceId::new(id.get()),
        }]),
        Step::Abandon,
    ])));

    runtime.tick().expect("the body cannot fail");
    assert!(runtime.instance(id).is_none());
    runtime.tick().expect("the fallback settles the ticket");
}

#[test]
fn an_operation_on_an_unknown_instance_is_reported_not_fatal() {
    let rig = rig(1);
    let (mut runtime, _) = start(&rig, interrupting(&rig), RuntimeConfig::default());
    runtime.set_arbiter(ArbiterSlot::new(Script::new(vec![Step::Finished(vec![
        Operation::Silence {
            instance: InstanceId::new(999),
        },
    ])])));

    let reports = runtime.tick().expect("the body cannot fail");
    assert!(
        reports
            .iter()
            .any(|report| matches!(report, Report::Action { .. })),
        "{reports:#?}"
    );
}

#[test]
fn the_policy_is_fixed_at_construction() {
    let rig = rig(1);
    let mut unbound = action(vec![yield_(), jump(-2)], &rig);
    unbound.header_mut().rig = Fingerprint::UNBOUND;
    let image = verified(unbound);

    let refused = Runtime::<_, Strict>::start(
        backend(&rig),
        image.clone(),
        Box::default(),
        RuntimeConfig::default(),
    );
    assert!(matches!(refused, Err((_, LoadError::Unbound))));

    let accepted = Runtime::<_, Permissive>::start(
        backend(&rig),
        image,
        Box::default(),
        RuntimeConfig::default(),
    );
    assert!(accepted.is_ok());
}

#[test]
fn replacing_the_arbiter_drains_the_old_notice_source() {
    let rig = rig(1);
    let (mut runtime, _) = start(&rig, interrupting(&rig), RuntimeConfig::default());

    let notice = Notice::new(Code::new("test.notice"), "old arbiter");
    let first = ArbiterSlot {
        arbiter: Box::new(Silent),
        notices: Some(Box::new(OneNotice(Some(notice)))),
    };
    assert!(runtime.set_arbiter(first).is_empty());

    let second = ArbiterSlot {
        arbiter: Box::new(Silent),
        notices: None,
    };
    let notices = runtime.set_arbiter(second);
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].cause.code.as_str(), "test.notice");
}

#[test]
fn a_load_binds_its_own_parameters_over_the_host_values() {
    let rig = rig(1);
    let mut next = action(vec![yield_(), jump(-2)], &rig);
    next.push_var_i(&name("slot"), 1, VarFlags::defaulted_input());

    let config = RuntimeConfig {
        resolver: Some(Box::new(Fixed(verified(next)))),
        params: Params::from_iter([("slot", "2")]),
        ..RuntimeConfig::default()
    };
    let (mut runtime, asker) = start(&rig, interrupting(&rig), config);
    runtime.set_arbiter(ArbiterSlot::new(Script::new(vec![Step::Finished(vec![
        Operation::load_with("next.csp", Params::from_iter([("slot", "9")])),
    ])])));

    runtime.tick().expect("the body cannot fail");
    runtime.tick().expect("the body cannot fail");

    let loaded = runtime
        .loaded()
        .iter()
        .find(|loaded| loaded.id != asker)
        .expect("the ruling loaded the next action");
    assert_eq!(
        runtime.instance(loaded.id).expect("still alive").vars_i(),
        [9],
        "the load's binding wins over the host's `--var`"
    );
}

#[test]
fn a_load_without_a_binding_still_uses_the_host_values() {
    let rig = rig(1);
    let mut next = action(vec![yield_(), jump(-2)], &rig);
    next.push_var_i(&name("slot"), 1, VarFlags::defaulted_input());

    let config = RuntimeConfig {
        resolver: Some(Box::new(Fixed(verified(next)))),
        params: Params::from_iter([("slot", "2")]),
        ..RuntimeConfig::default()
    };
    let (mut runtime, asker) = start(&rig, interrupting(&rig), config);
    runtime.set_arbiter(ArbiterSlot::new(Script::new(vec![Step::Finished(vec![
        Operation::load("next.csp"),
    ])])));

    runtime.tick().expect("the body cannot fail");
    runtime.tick().expect("the body cannot fail");

    let loaded = runtime
        .loaded()
        .iter()
        .find(|loaded| loaded.id != asker)
        .expect("the ruling loaded the next action");
    assert_eq!(
        runtime.instance(loaded.id).expect("still alive").vars_i(),
        [2]
    );
}

#[test]
fn an_interrupt_event_carries_the_reading_of_its_own_tick() {
    let rig = rig_with(&["m0"], &["x"], &[]);
    let mut image = action(vec![yield_(), yield_(), yield_(), intr(0)], &rig);
    image.push_reason("stuck");
    let (mut runtime, _) = start(&rig, verified(image), RuntimeConfig::default());

    let captured = Rc::new(RefCell::new(Vec::new()));
    runtime.set_arbiter(ArbiterSlot::new(Capture(Rc::clone(&captured))));

    for tick in 0..4 {
        runtime
            .body_mut()
            .set_sensor_f(0, f32::from(u8::try_from(tick).expect("four ticks fit")));
        runtime.tick().expect("the body cannot fail");
    }

    let events = captured.borrow();
    assert_eq!(events.len(), 1, "one interrupt fired");
    assert_eq!(events[0].tick, 3, "on the fourth tick");
    assert_eq!(
        events[0].sensors.f,
        vec![3.0],
        "the event carries the reading of the tick it fired on, not a later one"
    );
    assert_eq!(events[0].sensors.muscles_f, vec![0.0]);
}

#[test]
fn a_director_ruling_lands_before_the_arbiter_in_the_same_tick() {
    let rig = rig(1);
    let dir = cyberspine_testkit::scratch_dir("runtime/director-order");
    let path = dir.join("run.jsonl");
    let config = RuntimeConfig {
        resolver: Some(Box::new(Fixed(next_image(&rig)))),
        tape: Some(Tape::new(&path, 60, rig.fingerprint(), &Params::default())),
        ..RuntimeConfig::default()
    };
    let (mut runtime, id) = start(&rig, interrupting(&rig), config);
    runtime.set_arbiter(ArbiterSlot::new(Script::new(vec![Step::Finished(
        Vec::new(),
    )])));

    runtime.direct(DirectorCommand::Switch {
        action: "next.csp".into(),
        instance: None,
    });
    runtime.tick().expect("the body cannot fail");

    let outcomes = runtime.take_director_outcomes();
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    match &outcomes[0] {
        DirectorOutcome::Applied {
            tick,
            action,
            instance,
            ..
        } => {
            assert_eq!(*tick, 1);
            assert_eq!(&**action, "next.csp");
            assert!(runtime.instance(*instance).is_some());
        }
        other => panic!("expected the ruling to apply, got {other:?}"),
    }
    assert!(
        runtime.instance(id).is_none(),
        "the switch stopped the target"
    );

    runtime.finish().expect("the tape writes");
    let (_, rulings) = Tape::open(&path).expect("the tape reads").into_parts();
    assert_eq!(rulings.len(), 2, "{rulings:?}");
    assert!(rulings[0].director, "the director ruling comes first");
    assert!(rulings[0].ticket & (1 << 63) != 0, "a synthetic ticket");
    assert_eq!(
        rulings[0].operations,
        vec![
            Operation::load("next.csp"),
            Operation::Stop {
                instance: InstanceId::new(id.get()),
            },
        ]
    );
    assert!(!rulings[1].director);
    assert_eq!(rulings[1].tick, 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_director_switch_stops_its_target_and_starts_one_instance() {
    let rig = rig(1);
    let config = RuntimeConfig {
        resolver: Some(Box::new(Fixed(next_image(&rig)))),
        ..RuntimeConfig::default()
    };
    let (mut runtime, old) = start(&rig, interrupting(&rig), config);
    runtime.direct(DirectorCommand::Switch {
        action: "next.csp".into(),
        instance: None,
    });
    runtime.tick().expect("the body cannot fail");

    assert!(runtime.instance(old).is_none(), "the target was stopped");
    assert_eq!(runtime.instances(), 1, "exactly one new instance runs");
    let outcomes = runtime.take_director_outcomes();
    let started = match &outcomes[0] {
        DirectorOutcome::Applied {
            action, instance, ..
        } => {
            assert_eq!(&**action, "next.csp");
            *instance
        }
        other => panic!("expected the ruling to apply, got {other:?}"),
    };
    assert_ne!(started, old);
    assert!(runtime.instance(started).is_some());
}

#[test]
fn param_reloads_the_targets_image_without_an_action_directory() {
    let rig = rig(1);
    let (mut runtime, old) = start(&rig, slot_image(&rig, 1), RuntimeConfig::default());
    runtime.direct(DirectorCommand::Param {
        params: Params::from_iter([("slot", "9")]),
        instance: None,
    });
    runtime.tick().expect("the body cannot fail");

    assert!(runtime.instance(old).is_none(), "the target was stopped");
    assert_eq!(runtime.instances(), 1, "exactly one new instance runs");
    let outcomes = runtime.take_director_outcomes();
    let reloaded = match &outcomes[0] {
        DirectorOutcome::Applied {
            action, instance, ..
        } => {
            assert_eq!(&**action, "first.csp");
            *instance
        }
        other => panic!("expected the ruling to apply, got {other:?}"),
    };
    assert_ne!(reloaded, old);
    assert_eq!(
        runtime.instance(reloaded).expect("still alive").vars_i(),
        [9]
    );
}

#[test]
fn director_commands_apply_one_per_tick_in_order() {
    let rig = rig(1);
    let config = RuntimeConfig {
        resolver: Some(Box::new(Fixed(slot_image(&rig, 1)))),
        ..RuntimeConfig::default()
    };
    let (mut runtime, old) = start(&rig, slot_image(&rig, 1), config);
    runtime.direct(DirectorCommand::Switch {
        action: "next.csp".into(),
        instance: None,
    });
    runtime.direct(DirectorCommand::Param {
        params: Params::from_iter([("slot", "9")]),
        instance: None,
    });

    runtime.tick().expect("the body cannot fail");
    let first = runtime.take_director_outcomes();
    assert_eq!(first.len(), 1, "one command per tick: {first:?}");
    let switched = match &first[0] {
        DirectorOutcome::Applied { instance, .. } => *instance,
        other => panic!("expected the switch to apply, got {other:?}"),
    };
    assert!(runtime.instance(old).is_none());
    assert_eq!(runtime.instances(), 1);
    assert!(runtime.instance(switched).is_some());

    runtime.tick().expect("the body cannot fail");
    let second = runtime.take_director_outcomes();
    assert_eq!(
        second.len(),
        1,
        "the next tick applies the rest: {second:?}"
    );
    let reloaded = match &second[0] {
        DirectorOutcome::Applied {
            action, instance, ..
        } => {
            assert_eq!(&**action, "next.csp", "the param saw the switch's instance");
            *instance
        }
        other => panic!("expected the param to apply, got {other:?}"),
    };
    assert!(runtime.instance(switched).is_none());
    assert_eq!(runtime.instances(), 1);
    assert_eq!(
        runtime.instance(reloaded).expect("still alive").vars_i(),
        [9]
    );
}

#[test]
fn switching_away_a_parked_instance_does_not_resume_it() {
    let rig = rig(1);
    let config = RuntimeConfig {
        resolver: Some(Box::new(Fixed(next_image(&rig)))),
        ..RuntimeConfig::default()
    };
    let (mut runtime, id) = start(&rig, interrupting(&rig), config);
    runtime.set_arbiter(ArbiterSlot::new(Script::new(vec![Step::Finished(
        Vec::new(),
    )])));
    runtime.direct(DirectorCommand::Switch {
        action: "next.csp".into(),
        instance: None,
    });

    let reports = runtime.tick().expect("the body cannot fail");
    assert!(runtime.instance(id).is_none());
    assert_eq!(runtime.instances(), 1);
    assert!(
        !reports
            .iter()
            .any(|report| matches!(report, Report::Carry { .. } | Report::Action { .. })),
        "the stopped instance is not resumed: {reports:#?}"
    );
    let follow = runtime.tick().expect("the body cannot fail");
    assert!(
        !follow
            .iter()
            .any(|report| matches!(report, Report::Carry { .. } | Report::Action { .. })),
        "nothing stray follows: {follow:#?}"
    );
}

#[test]
fn a_replayed_director_load_that_fails_is_reported_and_the_replay_is_not_clean() {
    let rig = rig(1);
    let recorded = 1u64 << 63;
    let replay = Replay::from_records(
        std::path::Path::new("run.jsonl"),
        vec![Record {
            ticket: recorded,
            tick: 0,
            operations: vec![
                Operation::load("missing.csp"),
                Operation::Stop {
                    instance: InstanceId::new(0),
                },
            ],
            completion: Completion::Finished,
            director: true,
        }],
    );
    let report = replay.report();
    let (mut runtime, id) = start(&rig, slot_image(&rig, 1), RuntimeConfig::default());
    runtime.set_arbiter(ArbiterSlot {
        arbiter: Box::new(replay),
        notices: Some(Box::new(report)),
    });

    let reports = runtime.tick().expect("the body cannot fail");
    assert!(
        runtime.instance(id).is_none(),
        "the recorded stop still ran"
    );
    let (ticket, message) = reports
        .iter()
        .find_map(|report| match report {
            Report::Action { ticket, message } => Some((*ticket, message.clone())),
            _ => None,
        })
        .expect("the failed replay load is reported");
    assert_eq!(
        ticket.get(),
        recorded,
        "the report keeps the recorded ticket"
    );
    assert!(message.contains("missing.csp"), "{message}");
    let notices = runtime.take_notices();
    assert!(
        notices
            .iter()
            .any(|notice| notice.cause.code.as_str() == REPLAY_FAILED.as_str()),
        "the replay accounting does not look clean: {notices:?}"
    );
}

#[test]
fn a_replayed_director_record_keeps_its_ticket_and_surfaces_a_mismatch() {
    let rig = rig(1);
    let recorded = (1u64 << 63) | 7;
    let dir = cyberspine_testkit::scratch_dir("runtime/replay-director-ticket");
    let log = dir.join("decisions.jsonl");
    let config = RuntimeConfig {
        decisions: Some(Log::create(&log).expect("the log is created")),
        ..RuntimeConfig::default()
    };
    let replay = Replay::from_records(
        std::path::Path::new("run.jsonl"),
        vec![Record {
            ticket: recorded,
            tick: 0,
            operations: vec![Operation::Stop {
                instance: InstanceId::new(0),
            }],
            completion: Completion::Finished,
            director: true,
        }],
    );
    let (mut runtime, _) = start(&rig, slot_image(&rig, 1), config);
    let report = replay.report();
    runtime.set_arbiter(ArbiterSlot {
        arbiter: Box::new(replay),
        notices: Some(Box::new(report)),
    });

    let reports = runtime.tick().expect("the body cannot fail");
    let mismatch = reports
        .iter()
        .find_map(|report| match report {
            Report::Action { ticket, message } if ticket.get() == recorded => Some(message.clone()),
            _ => None,
        })
        .expect("the mismatch is visible");
    assert!(mismatch.contains(&recorded.to_string()), "{mismatch}");
    assert!(
        mismatch.contains(&(1u64 << 63).to_string()),
        "the expected ticket is named: {mismatch}"
    );
    let notices = runtime.take_notices();
    assert!(
        notices
            .iter()
            .any(|notice| notice.cause.code.as_str() == REPLAY_FAILED.as_str()),
        "the mismatch is a replay failure: {notices:?}"
    );

    runtime.finish().expect("the log writes");
    let text = std::fs::read_to_string(&log).expect("the log reads");
    assert!(text.contains(&format!("\"ticket\":{recorded}")), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

struct Known(&'static str, VerifiedImage);

impl ActionResolver for Known {
    fn actions(&self) -> Vec<Box<str>> {
        vec![self.0.into()]
    }

    fn resolve(&self, action: &str) -> Result<VerifiedImage, ActionError> {
        if action == self.0 {
            Ok(self.1.clone())
        } else {
            Err(ActionError::Unknown(action.to_owned()))
        }
    }
}

fn assert_clean_replay(rig: &Rig, tape: &std::path::Path, old: cyberspine_runtime::InstanceId) {
    let (_, rulings) = Tape::open(tape).expect("the tape reads").into_parts();
    let replay = Replay::from_records(std::path::Path::new("run.jsonl"), rulings);
    let report = replay.report();
    let (mut runtime, _) = start(rig, slot_image(rig, 1), RuntimeConfig::default());
    runtime.set_arbiter(ArbiterSlot {
        arbiter: Box::new(replay),
        notices: Some(Box::new(report)),
    });
    let reports = runtime.tick().expect("the body cannot fail");
    assert!(
        !reports
            .iter()
            .any(|report| matches!(report, Report::Action { .. })),
        "the clean replay reports no action failure: {reports:#?}"
    );
    let notices = runtime.take_notices();
    assert!(
        !notices
            .iter()
            .any(|notice| notice.cause.code.as_str() == REPLAY_FAILED.as_str()),
        "the clean replay raises no replay-failed notice: {notices:?}"
    );
    assert!(runtime.instance(old).is_none(), "the target stays stopped");
    let _ = runtime.finish();
}

#[test]
fn a_live_failed_switch_records_only_its_stop_and_replays_cleanly() {
    let rig = rig(1);
    let dir = cyberspine_testkit::scratch_dir("runtime/failed-switch-replay");
    let resolvers: [(&str, Option<Box<dyn ActionResolver>>); 2] = [
        ("no-actions", None),
        (
            "unknown-action",
            Some(Box::new(Known("known.csp", next_image(&rig)))),
        ),
    ];
    for (name, resolver) in resolvers {
        let tape = dir.join(format!("{name}.jsonl"));
        let config = RuntimeConfig {
            resolver,
            tape: Some(Tape::new(&tape, 60, rig.fingerprint(), &Params::default())),
            ..RuntimeConfig::default()
        };
        let (mut runtime, old) = start(&rig, slot_image(&rig, 1), config);
        runtime.direct(DirectorCommand::Switch {
            action: "missing.csp".into(),
            instance: None,
        });
        runtime.tick().expect("the body cannot fail");
        let outcomes = runtime.take_director_outcomes();
        assert!(
            matches!(outcomes.as_slice(), [DirectorOutcome::Failed { .. }]),
            "{name}: {outcomes:?}"
        );
        assert!(
            runtime.instance(old).is_none(),
            "{name}: the target stopped"
        );
        runtime.finish().expect("the tape writes");

        let (_, rulings) = Tape::open(&tape).expect("the tape reads").into_parts();
        assert_eq!(rulings.len(), 1, "{name}: {rulings:?}");
        assert!(rulings[0].director, "{name}");
        assert_eq!(
            rulings[0].operations,
            vec![Operation::Stop { instance: old }],
            "{name}: only the applied stop is recorded"
        );
        assert_eq!(
            rulings[0].ticket & (1 << 62),
            0,
            "{name}: a switch keeps the kind bit clear"
        );
        assert_clean_replay(&rig, &tape, old);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_live_failed_param_records_only_its_stop_and_replays_cleanly() {
    let rig = rig(1);
    let dir = cyberspine_testkit::scratch_dir("runtime/failed-param-replay");
    let tape = dir.join("run.jsonl");
    let config = RuntimeConfig {
        tape: Some(Tape::new(&tape, 60, rig.fingerprint(), &Params::default())),
        ..RuntimeConfig::default()
    };
    let (mut runtime, old) = start(&rig, slot_image(&rig, 1), config);
    runtime.direct(DirectorCommand::Param {
        params: Params::from_iter([("slot", "sword")]),
        instance: None,
    });
    runtime.tick().expect("the body cannot fail");
    let outcomes = runtime.take_director_outcomes();
    assert!(
        matches!(outcomes.as_slice(), [DirectorOutcome::Failed { .. }]),
        "{outcomes:?}"
    );
    assert!(runtime.instance(old).is_none(), "the target stopped");
    runtime.finish().expect("the tape writes");

    let (_, rulings) = Tape::open(&tape).expect("the tape reads").into_parts();
    assert_eq!(rulings.len(), 1, "{rulings:?}");
    assert!(rulings[0].director);
    assert_eq!(
        rulings[0].operations,
        vec![Operation::Stop { instance: old }],
        "only the applied stop is recorded"
    );
    assert_ne!(
        rulings[0].ticket & (1 << 62),
        0,
        "a param carries its kind bit"
    );
    assert_clean_replay(&rig, &tape, old);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_malformed_param_record_reports_without_panicking() {
    let rig = rig(1);
    let recorded = (1u64 << 63) | (1u64 << 62);
    let replay = Replay::from_records(
        std::path::Path::new("run.jsonl"),
        vec![Record {
            ticket: recorded,
            tick: 0,
            operations: vec![Operation::load("first.csp")],
            completion: Completion::Finished,
            director: true,
        }],
    );
    let report = replay.report();
    let (mut runtime, id) = start(&rig, slot_image(&rig, 1), RuntimeConfig::default());
    runtime.set_arbiter(ArbiterSlot {
        arbiter: Box::new(replay),
        notices: Some(Box::new(report)),
    });
    let reports = runtime.tick().expect("the body cannot fail");
    assert!(
        reports.iter().any(
            |report| matches!(report, Report::Action { ticket, .. } if ticket.get() == recorded)
        ),
        "the malformed record is reported: {reports:#?}"
    );
    let notices = runtime.take_notices();
    assert!(
        notices
            .iter()
            .any(|notice| notice.cause.code.as_str() == REPLAY_FAILED.as_str()),
        "the malformed record is a replay failure: {notices:?}"
    );
    assert!(runtime.instance(id).is_some(), "nothing was applied");
}
