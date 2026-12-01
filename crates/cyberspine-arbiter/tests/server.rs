//! The server's per-connection state, without a socket.
//!
//! `seq` deduplication exists so a transport buffer retry is a lookup instead of
//! a second delivery — a fact about one connection. These tests pin that a fresh
//! connection starts with a fresh cursor.

use cyberspine_arbiter::wire::{self, Hello, Kind, Tick};
use cyberspine_arbiter::{
    Arbiter, Batch, Connection, Decision, InstanceId, InterruptEvent, Ruling, Sensors, Server,
    TicketId, Vocabulary,
};

/// Counts what it was asked to deliver and answers one `Finished` per event.
#[derive(Default)]
struct Counter {
    delivered: Vec<TicketId>,
    opened: Option<Vocabulary>,
}

impl Arbiter for Counter {
    fn open(&mut self, vocabulary: Vocabulary) {
        self.opened = Some(vocabulary);
    }

    fn deliver(&mut self, event: InterruptEvent) {
        self.delivered.push(event.ticket);
    }

    fn take(&mut self, _now: u64) -> Batch {
        Batch::from(
            self.delivered
                .drain(..)
                .map(|ticket| Decision {
                    ticket,
                    ruling: Ruling::finished(Vec::new()),
                })
                .collect::<Vec<_>>(),
        )
    }
}

fn event(seq: u64) -> InterruptEvent {
    InterruptEvent {
        ticket: TicketId::new(seq),
        instance: InstanceId::new(0),
        pc: 0,
        tick: 0,
        format: "x".to_owned().into_boxed_str(),
        reason: "x".to_owned().into_boxed_str(),
        action: "a.csp".to_owned().into_boxed_str(),
        instances: Vec::new(),
        actions: Vec::new(),
        image_hash: [0; 32],
        sensors: Sensors::default(),
    }
}

fn tick(seq: u64) -> Vec<u8> {
    let mut frame = Vec::new();
    wire::encode(
        Kind::Tick,
        &Tick {
            seq,
            now: 0,
            events: vec![event(seq)],
        },
        &mut frame,
    )
    .expect("the tick encodes");
    frame
}

fn hello() -> Vec<u8> {
    hello_for(Vocabulary::default())
}

fn hello_for(vocabulary: Vocabulary) -> Vec<u8> {
    let mut frame = Vec::new();
    wire::encode(
        Kind::Hello,
        &Hello {
            version: wire::VERSION,
            client: "test".to_owned(),
            vocabulary,
        },
        &mut frame,
    )
    .expect("the hello encodes");
    frame
}

fn kind(frame: &[u8]) -> Kind {
    let (kind, _) = wire::split(frame).expect("a reply is one frame");
    kind
}

#[test]
fn a_new_connection_does_not_answer_with_the_previous_connections_reply() {
    let mut server = Server::new(Counter::default(), "test".to_owned());
    let mut first = Connection::default();
    let mut second = Connection::default();

    // The first host introduces itself and ticks once, then goes away. Its reply
    // is what the server's buffer holds when the second host introduces itself.
    assert_eq!(kind(server.answer(&mut first, &hello())), Kind::Hello);
    assert_eq!(kind(server.answer(&mut first, &tick(0))), Kind::Tick);
    assert_eq!(kind(server.answer(&mut second, &hello())), Kind::Hello);

    // The second host's first tick reuses `seq` 0. It must be answered, not
    // served from the previous connection's buffer.
    let reply = server.answer(&mut second, &tick(0));
    assert_eq!(
        kind(reply),
        Kind::Tick,
        "a fresh connection was handed the previous connection's reply"
    );

    let (_, payload) = wire::split(reply).expect("a reply is one frame");
    let rulings: wire::Rulings = wire::decode(payload).expect("the reply is rulings");
    assert_eq!(
        rulings.decisions.len(),
        1,
        "the second host's event was delivered and answered"
    );
}

#[test]
fn a_retry_on_one_connection_is_still_a_lookup() {
    let mut server = Server::new(Counter::default(), "test".to_owned());
    let mut connection = Connection::default();

    assert_eq!(kind(server.answer(&mut connection, &hello())), Kind::Hello);
    let first = server.answer(&mut connection, &tick(0)).to_vec();
    let retry = server.answer(&mut connection, &tick(0)).to_vec();

    assert_eq!(first, retry, "the retry is answered from the buffer");
    let (_, payload) = wire::split(&retry).expect("a reply is one frame");
    let rulings: wire::Rulings = wire::decode(payload).expect("the reply is rulings");
    assert_eq!(
        rulings.decisions.len(),
        1,
        "the retried frame was not delivered a second time"
    );
}

#[test]
fn a_tick_before_the_hello_is_refused() {
    let mut server = Server::new(Counter::default(), "test".to_owned());
    let mut connection = Connection::default();

    assert_eq!(
        kind(server.answer(&mut connection, &tick(0))),
        Kind::Error,
        "the arbiter was never told which body the values belong to"
    );
    assert!(server.arbiter().opened.is_none());
}

#[test]
fn the_arbiter_is_opened_with_the_bodys_vocabulary() {
    let mut server = Server::new(Counter::default(), "test".to_owned());
    let mut connection = Connection::default();
    let body = Vocabulary {
        muscles_f: vec!["forward".into()],
        sensors_i: vec!["bumps".into()],
        ..Vocabulary::default()
    };

    assert_eq!(
        kind(server.answer(&mut connection, &hello_for(body.clone()))),
        Kind::Hello
    );
    assert_eq!(server.arbiter().opened.as_ref(), Some(&body));
}

#[test]
fn a_second_hello_for_another_body_is_refused() {
    let mut server = Server::new(Counter::default(), "test".to_owned());
    let mut connection = Connection::default();

    let first = Vocabulary {
        sensors_i: vec!["bumps".into()],
        ..Vocabulary::default()
    };
    let second = Vocabulary {
        sensors_i: vec!["hits".into()],
        ..Vocabulary::default()
    };

    assert_eq!(
        kind(server.answer(&mut connection, &hello_for(first.clone()))),
        Kind::Hello
    );
    assert_eq!(
        kind(server.answer(&mut connection, &hello_for(second))),
        Kind::Error,
        "one arbiter serves one body"
    );
    assert_eq!(server.arbiter().opened.as_ref(), Some(&first));
}
