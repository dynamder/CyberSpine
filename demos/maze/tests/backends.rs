//! One body, three packagings: the same image must produce the same tick
//! stream and the same picture whichever way the body is reached.

use std::path::PathBuf;

use cyberspine_backend::{BackendSpec, dylib, rpc};
use cyberspine_core::rig::BoundFingerprint;
use cyberspine_demo_maze::{
    Body, Error, MANIFEST, MAX_TICKS, SOURCE, Session,
    render::{self, Charset, Style},
};
use cyberspine_demo_maze_world::{MazeBackend, rig};
use cyberspine_runtime::{Backend, LoadError, MuscleCommand};

const STYLE: Style = Style {
    charset: Charset::Ascii,
    color: false,
};

/// Walk both sessions in lockstep and prove they saw the same ticks.
fn same_walk(mut linked: Session, mut other: Session) {
    let mut frames = 0usize;
    loop {
        let left = linked.scene().expect("the linked body cannot fail");
        let right = other.scene().expect("the other packaging answers");

        assert_eq!(left.tick, right.tick, "frame {frames}");
        assert_eq!(
            render::frame(linked.grid(), &left, STYLE),
            render::frame(other.grid(), &right, STYLE),
            "the picture at tick {}",
            left.tick
        );
        assert_eq!(left.trail, right.trail, "the trail at tick {}", left.tick);
        assert_eq!(
            left.reports, right.reports,
            "the rulings at tick {}",
            left.tick
        );

        if !linked.running() {
            break;
        }
        assert!(other.running(), "both packagings halt at the same tick");

        let dt = f64::from(linked.dt());
        linked.advance(dt).expect("the linked body cannot fail");
        other.advance(dt).expect("the other packaging answers");

        frames += 1;
        assert!(frames <= MAX_TICKS as usize, "the walk never ended");
    }

    assert_eq!(commands(&linked), commands(&other));

    let linked = linked.outcome().expect("the linked body cannot fail");
    let other = other.outcome().expect("the other packaging answers");
    assert_eq!(other, linked);
    assert_eq!(
        (linked.moves, linked.turns, linked.bumps),
        (26, 6, 4),
        "the odometer crosses the boundary unchanged"
    );
}

/// The command vector as bits: `Option<f32>` equality would call `-0.0` equal
/// to `0.0`, and `docs/backend.md` promises a bit-identical trace.
fn commands(session: &Session) -> Vec<(u64, Vec<Option<u32>>)> {
    session
        .trace()
        .map(|tick| {
            (
                tick.now,
                tick.commands
                    .iter()
                    .map(|command| match command {
                        Some(MuscleCommand::F32(value)) => Some(value.to_bits()),
                        _ => None,
                    })
                    .collect(),
            )
        })
        .collect()
}

fn serve_maze() -> String {
    let (address, _server) = rpc::spawn(
        "127.0.0.1:0",
        MazeBackend::new(),
        MANIFEST.to_owned(),
        "test".to_owned(),
    )
    .expect("the body binds its address");
    address.to_string()
}

#[test]
fn a_remote_body_walks_and_draws_the_same_maze() {
    let address = serve_maze();
    let linked = Session::embedded().expect("the linked body loads");
    let remote = Session::external(&BackendSpec::Rpc(address)).expect("the remote body answers");

    same_walk(linked, remote);
}

#[test]
fn an_image_for_another_rig_never_reaches_a_remote_tick() {
    let address = serve_maze();
    let body = Body::external(&BackendSpec::Rpc(address)).expect("the remote body answers");

    let swapped = MANIFEST.replace(
        "\"marker_red\", \"marker_blue\"",
        "\"marker_blue\", \"marker_red\"",
    );
    assert_ne!(swapped, MANIFEST);

    let error = match Session::open(SOURCE, &swapped, body) {
        Ok(_) => panic!("an image for another rig must not load"),
        Err(error) => error,
    };

    assert!(
        matches!(error, Error::Load(LoadError::RigMismatch { .. })),
        "{error}"
    );
}

#[test]
fn a_library_walks_and_draws_the_same_maze() {
    let linked = Session::embedded().expect("the linked body loads");
    let loaded = Session::external(&BackendSpec::Dylib(library())).expect("the library loads");

    same_walk(linked, loaded);
}

#[test]
fn the_dynamic_library_is_its_own_artifact() {
    let body = dylib::open(&library()).expect("the shared library loads");

    assert_eq!(body.build_id(), "cyberspine-demo-maze-dylib/0.1.0");
    assert_eq!(
        body.fingerprint(),
        BoundFingerprint::of(&rig()),
        "the library embeds the body's manifest, not the host's"
    );
}

/// The body's shared library, built by any build of the workspace.
fn library() -> PathBuf {
    cyberspine_testkit::fixture_library("cyberspine-demo-maze-dylib")
}
