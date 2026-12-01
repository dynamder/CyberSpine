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
use cyberspine_runtime::{
    ActionError, ActionResolver, ArbiterSlot, DummyBackend, LoadError, Permissive, Report, Runtime,
    RuntimeConfig, Strict,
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
