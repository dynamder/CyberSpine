//! The ticket contract around `Vm`: stop, resume, replace and fallback.

use std::collections::VecDeque;

use cyberspine_arbiter::{
    Arbiter, Batch, Completion, Decision, InstanceId, InterruptEvent, Notice, NoticeSource,
    Operation, Ruling, TicketId,
};
use cyberspine_core::binfmt::load::VerifiedImage;
use cyberspine_core::rig::{Fingerprint, Rig};
use cyberspine_diag::Code;
use cyberspine_testkit::{action, fmovi, halt, intr, jump, reg, rig, verified, yield_};
use cyberspine_vm::{
    ActionError, ActionResolver, ArbiterSlot, DummyBackend, LoadError, Permissive, Report, Strict,
    Vm, VmConfig,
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
    config: VmConfig,
) -> (Vm<DummyBackend, Strict>, cyberspine_vm::InstanceId) {
    Vm::start(backend(rig), image, "first.csp".into(), config)
        .map_err(|(_, error)| error)
        .expect("the image fits the body")
}

#[test]
fn stop_in_an_unfinished_round_leaves_the_ticket_live() {
    let rig = rig(1);
    let config = VmConfig {
        resolver: Some(Box::new(Fixed(next_image(&rig)))),
        ..VmConfig::default()
    };
    let (mut vm, id) = start(&rig, interrupting(&rig), config);
    vm.set_arbiter(ArbiterSlot::new(Script::new(vec![
        Step::Unfinished(vec![Operation::Stop {
            instance: InstanceId::new(id.get()),
        }]),
        Step::Finished(vec![Operation::Load {
            action: "next.csp".into(),
        }]),
    ])));

    let first = vm.tick().expect("the body cannot fail");
    assert!(vm.instance(id).is_none(), "the stop removed the asker");
    assert_eq!(vm.loaded().len(), 1, "the stop is recorded, not erased");

    let second = vm.tick().expect("the body cannot fail");
    assert_eq!(vm.loaded().len(), 2, "the later round still ran");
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
    let (mut vm, id) = start(&rig, interrupting(&rig), VmConfig::default());
    vm.set_arbiter(ArbiterSlot::new(Script::new(vec![Step::Finished(
        Vec::new(),
    )])));

    vm.tick().expect("the body cannot fail");
    vm.tick().expect("the body cannot fail");

    assert_eq!(
        vm.instance(id)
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
    let (mut vm, id) = start(&rig, interrupting(&rig), VmConfig::default());
    vm.set_arbiter(ArbiterSlot::new(Script::new(vec![Step::Finished(vec![
        Operation::Stop {
            instance: InstanceId::new(id.get()),
        },
    ])])));

    vm.tick().expect("the body cannot fail");
    assert!(vm.instance(id).is_none());
}

#[test]
fn replacing_the_arbiter_redelivers_the_pending_ticket() {
    let rig = rig(1);
    let (mut vm, id) = start(&rig, interrupting(&rig), VmConfig::default());
    vm.set_arbiter(ArbiterSlot::new(Silent));
    vm.tick().expect("the body cannot fail");
    assert!(vm.instance(id).is_some(), "nothing answered yet");

    vm.set_arbiter(ArbiterSlot::new(Script::new(vec![Step::Finished(
        Vec::new(),
    )])));
    vm.tick().expect("the body cannot fail");
    vm.tick().expect("the body cannot fail");

    assert_eq!(
        vm.instance(id).expect("resumed").registers().get_f(reg(1)),
        0.5
    );
}

#[test]
fn an_abandoned_ticket_without_an_instance_does_not_panic() {
    let rig = rig(1);
    let (mut vm, id) = start(&rig, interrupting(&rig), VmConfig::default());
    vm.set_arbiter(ArbiterSlot::new(Script::new(vec![
        Step::Unfinished(vec![Operation::Stop {
            instance: InstanceId::new(id.get()),
        }]),
        Step::Abandon,
    ])));

    vm.tick().expect("the body cannot fail");
    assert!(vm.instance(id).is_none());
    vm.tick().expect("the fallback settles the ticket");
}

#[test]
fn an_operation_on_an_unknown_instance_is_reported_not_fatal() {
    let rig = rig(1);
    let (mut vm, _) = start(&rig, interrupting(&rig), VmConfig::default());
    vm.set_arbiter(ArbiterSlot::new(Script::new(vec![Step::Finished(vec![
        Operation::Silence {
            instance: InstanceId::new(999),
        },
    ])])));

    let reports = vm.tick().expect("the body cannot fail");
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

    let refused = Vm::<_, Strict>::start(
        backend(&rig),
        image.clone(),
        Box::default(),
        VmConfig::default(),
    );
    assert!(matches!(refused, Err((_, LoadError::Unbound))));

    let accepted =
        Vm::<_, Permissive>::start(backend(&rig), image, Box::default(), VmConfig::default());
    assert!(accepted.is_ok());
}

#[test]
fn replacing_the_arbiter_drains_the_old_notice_source() {
    let rig = rig(1);
    let (mut vm, _) = start(&rig, interrupting(&rig), VmConfig::default());

    let notice = Notice::new(Code::new("test.notice"), "old arbiter");
    let first = ArbiterSlot {
        arbiter: Box::new(Silent),
        notices: Some(Box::new(OneNotice(Some(notice)))),
    };
    assert!(vm.set_arbiter(first).is_empty());

    let second = ArbiterSlot {
        arbiter: Box::new(Silent),
        notices: None,
    };
    let notices = vm.set_arbiter(second);
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].cause.code.as_str(), "test.notice");
}
