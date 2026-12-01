//! End to end through a real shared library.
//!
//! The library is a workspace member, so a build or a workspace test run has
//! already produced it; the test only has to find it.

#![cfg(feature = "dylib")]

#[path = "../../cyberspine-backend-fixture/src/body.rs"]
mod body;

// The fixture crate depends on this one, so its source is included rather than
// linked: a dev-dependency would be a package cycle.
#[path = "../../cyberspine-panic-fixture/src/body.rs"]
mod panic_body;

use std::path::PathBuf;

use cyberspine_backend::dylib;
use cyberspine_rig::BoundFingerprint;
use cyberspine_runtime::{Backend, MuscleCommand, Runtime, RuntimeConfig, Shape, Strict};
use cyberspine_testkit as testkit;

fn fixture() -> PathBuf {
    testkit::fixture_library("cyberspine-backend-fixture")
}

/// Four ticks of a program that publishes both muscles every tick.
fn trace<B: Backend>(body: B) -> Vec<Vec<Option<MuscleCommand>>> {
    let rig = body::rig();
    let image = testkit::verified(testkit::action(
        vec![
            testkit::sense(1, 2),
            testkit::excite(1, 1),
            testkit::fmovi(2, 0.5),
            testkit::excite(0, 2),
            testkit::flush(),
            testkit::yield_(),
            testkit::jump(-7),
        ],
        &rig,
    ));

    let (mut session, _) =
        Runtime::<_, Strict>::start(body, image, Box::default(), RuntimeConfig::default())
            .map_err(|(_, error)| error)
            .expect("the image fits the body");
    session.set_tracing(true);
    for _ in 0..4 {
        session.tick().expect("the body answers");
    }
    session.trace().map(|tick| tick.commands.to_vec()).collect()
}

#[test]
fn the_fixture_manifest_and_body_declare_the_same_rig() {
    let manifest = cyberspine_manifest::from_json(body::RIG_JSON)
        .expect("the fixture manifest parses")
        .rig;

    assert_eq!(manifest, body::rig());
}

#[test]
fn a_library_declares_the_same_body_as_the_linked_type() {
    let loaded = dylib::open(&fixture()).expect("the fixture loads");

    assert_eq!(
        loaded.fingerprint(),
        BoundFingerprint::of(&body::rig()),
        "the manifest the library embeds is the rig the linked body hashes"
    );
    assert_eq!(
        loaded.shape(),
        Shape {
            muscles_f: 2,
            muscles_i: 0,
            sensors_f: 1,
            sensors_i: 1
        }
    );
    assert_eq!(loaded.build_id(), "cyberspine-backend-fixture/0.1.0");
}

#[test]
fn a_library_produces_the_same_trace_as_the_linked_body() {
    let linked = trace(body::Fixture::new());
    let loaded = trace(dylib::open(&fixture()).expect("the fixture loads"));

    assert_eq!(loaded, linked, "one body, two packagings, one trace");
    assert_eq!(
        linked[1],
        vec![Some(MuscleCommand::F32(0.5)), Some(MuscleCommand::F32(1.0)),],
        "the sensor crossed the boundary and drove the second muscle"
    );
}

#[test]
fn a_missing_library_names_the_path_it_could_not_load() {
    let missing = std::env::temp_dir().join("cyberspine-absent-body.dll");

    let error = dylib::open(&missing).expect_err("the file does not exist");

    assert!(
        error.to_string().contains("cyberspine-absent-body"),
        "{error}"
    );
}

fn panic_fixture() -> PathBuf {
    testkit::fixture_library("cyberspine-panic-fixture")
}

#[test]
fn the_panic_fixture_is_the_body_its_manifest_describes() {
    let declared = cyberspine_manifest::from_json(panic_body::RIG_JSON)
        .expect("the manifest parses")
        .rig;

    assert_eq!(declared, panic_body::rig());
    assert_eq!(
        panic_body::Panicky::new().fingerprint(),
        BoundFingerprint::of(&declared)
    );
}

/// A body that panics is an ABI failure (`4`), not an unwind into the host: the
/// `catch_unwind` in `export!` is the difference between this test running and
/// the whole process aborting (`docs/backend.md` §5).
#[test]
fn a_panicking_body_returns_a_status_instead_of_unwinding_into_the_host() {
    let loaded = dylib::open(&panic_fixture()).expect("the fixture introduces itself");
    let image = testkit::verified(testkit::action(Vec::new(), &panic_body::rig()));
    let (mut session, _) =
        Runtime::<_, Strict>::start(loaded, image, Box::default(), RuntimeConfig::default())
            .map_err(|(_, error)| error)
            .expect("the image fits the body");

    let error = session
        .tick()
        .expect_err("the body panics on the first sample");
    let message = error.to_string();

    assert!(
        message.contains("the body panicked (4)"),
        "the status has to be PANIC: {message}"
    );
    assert!(
        message.contains(panic_body::PANIC_REASON),
        "the panic message crosses the boundary through last_error: {message}"
    );
}
