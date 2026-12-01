//! End to end over a real socket.
//!
//! The host half never blocks: a reply can arrive one or more `take` calls after
//! the tick that sent it, which is exactly what an arbiter that thinks for a
//! while needs.

#![cfg(feature = "rpc")]

use std::time::Duration;

use cyberspine_arbiter::{
    Arbiter, Batch, Completion, InstanceId, InterruptEvent, RpcArbiter, Sensors, TicketId,
    Vocabulary, rpc,
};
use cyberspine_arbiter_fixture::Scripted;

fn event() -> InterruptEvent {
    InterruptEvent {
        ticket: TicketId::new(9),
        instance: InstanceId::new(0),
        pc: 1,
        tick: 3,
        format: "x={f1}".into(),
        reason: "x=0.5".into(),
        action: "actions/idle.csp".into(),
        instances: Vec::new(),
        actions: Vec::new(),
        image_hash: [0; 32],
        sensors: Sensors::default(),
    }
}

/// Poll until the arbiter reports something, or give up.
fn next_batch(arbiter: &mut RpcArbiter, now: u64) -> Batch {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let batch = arbiter.take(now);
        if !batch.decisions.is_empty() || batch.failure.is_some() {
            return batch;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the arbiter did not answer in time"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn two_rounds_cross_a_socket() {
    let (address, thread) = rpc::spawn(
        "127.0.0.1:0",
        Scripted::new(None),
        "fixture/over-tcp".to_owned(),
    )
    .expect("the listener binds");

    let mut arbiter = rpc::connect_with_timeout(
        &address.to_string(),
        Duration::from_secs(2),
        &Vocabulary::default(),
    )
    .expect("the arbiter connects");

    arbiter.deliver(event());

    let first = next_batch(&mut arbiter, 0);
    assert!(first.failure.is_none(), "{:?}", first.failure);
    assert_eq!(first.decisions.len(), 1);
    assert_eq!(first.decisions[0].ticket, TicketId::new(9));
    assert!(matches!(
        first.decisions[0].ruling.completion,
        Completion::Unfinished
    ));

    let second = next_batch(&mut arbiter, 1);
    assert!(second.failure.is_none(), "{:?}", second.failure);
    assert!(matches!(
        second.decisions[0].ruling.completion,
        Completion::Finished
    ));

    drop(arbiter);
    let _ = thread;
}

#[test]
fn a_missing_arbiter_names_the_address_it_could_not_reach() {
    let error = rpc::connect_with_timeout(
        "127.0.0.1:1",
        Duration::from_secs(2),
        &Vocabulary::default(),
    )
    .expect_err("nothing listens there");

    assert!(error.to_string().contains("127.0.0.1:1"), "{error}");
}

/// A connection that says nothing must not own the service.
#[test]
fn a_silent_connection_does_not_block_the_next_host() {
    let (address, _thread) = rpc::spawn(
        "127.0.0.1:0",
        Scripted::new(None),
        "fixture/over-tcp".to_owned(),
    )
    .expect("the listener binds");

    // A host that connects and never speaks, or a socket that was partitioned:
    // the server must not park on it.
    let silent = std::net::TcpStream::connect(address).expect("the raw connection lands");
    std::thread::sleep(Duration::from_millis(50));

    let mut arbiter = rpc::connect_with_timeout(
        &address.to_string(),
        Duration::from_secs(2),
        &Vocabulary::default(),
    )
    .expect("a second host is served while the first is silent");
    arbiter.deliver(event());

    let batch = next_batch(&mut arbiter, 0);
    assert_eq!(batch.decisions.len(), 1, "the second host was served");

    drop(silent);
}

/// Two live hosts, served at the same time: the first one's connection stays
/// open while the second is answered.
#[test]
fn a_second_host_is_served_while_the_first_is_connected() {
    let (address, _thread) = rpc::spawn(
        "127.0.0.1:0",
        Scripted::new(None),
        "fixture/over-tcp".to_owned(),
    )
    .expect("the listener binds");

    let mut first = rpc::connect_with_timeout(
        &address.to_string(),
        Duration::from_secs(2),
        &Vocabulary::default(),
    )
    .expect("the first host connects");
    first.deliver(event());

    // The fixture answers in two rounds. Drain both before the second host
    // connects, so its batch cannot carry the first host's finished ruling: the
    // arbiter is shared, and a batch that also reports another host's event is
    // legal (`docs/interrupt.md` §7.6).
    let opening = next_batch(&mut first, 0);
    assert_eq!(opening.decisions.len(), 1);
    assert!(matches!(
        opening.decisions[0].ruling.completion,
        Completion::Unfinished
    ));
    let settled = next_batch(&mut first, 1);
    assert!(matches!(
        settled.decisions[0].ruling.completion,
        Completion::Finished
    ));

    let mut second = rpc::connect_with_timeout(
        &address.to_string(),
        Duration::from_secs(2),
        &Vocabulary::default(),
    )
    .expect("a second host connects while the first is still open");
    second.deliver(event());
    assert_eq!(next_batch(&mut second, 2).decisions.len(), 1);

    drop(first);
    drop(second);
}
