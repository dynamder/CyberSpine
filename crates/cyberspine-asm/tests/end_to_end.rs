//! Source → image → host: the bytes the assembler writes are what actually run,
//! and they only run against the rig they were assembled for.

use cyberspine_asm::assembler::{generate_image, parse};
use cyberspine_core::binfmt::load::VerifiedImage;
use cyberspine_core::rig::Rig;
use cyberspine_runtime::{DummyBackend, MuscleCommand, Runtime, RuntimeConfig, Strict};
use cyberspine_testkit::name as n;

const SOURCE: &str = r#"
.layer 0
.clock hz = 60
.fuel 4096
.max_wait 600.0

FMOVI   f1, 0.5
FEXCITE mouth, f1
FLUSH
YIELD
FMOVI   f1, 1.0
FEXCITE mouth, f1
FLUSH
HALT
"#;

#[test]
fn an_assembled_source_runs_and_produces_the_expected_commands() {
    let rig = Rig::new("end-to-end", 1).muscle_f(n("mouth"));

    let asm = parse(SOURCE).expect("the source parses");
    let image = generate_image(&asm, &rig).expect("the source assembles");

    let bytes = image.to_bytes();
    let loaded = VerifiedImage::from_bytes(&bytes).expect("the assembler's own output loads");

    let (mut host, _) = Runtime::<_, Strict>::start(
        DummyBackend::new(rig),
        loaded,
        Box::default(),
        RuntimeConfig::default(),
    )
    .map_err(|(_, error)| error)
    .expect("the backend implements the rig the image was assembled for");
    host.set_tracing(true);

    for _ in 0..3 {
        host.tick().expect("the dummy backend cannot fail");
    }

    let commands: Vec<Vec<Option<MuscleCommand>>> =
        host.trace().map(|tick| tick.commands.to_vec()).collect();

    assert_eq!(
        commands,
        vec![
            vec![Some(MuscleCommand::F32(0.5))],
            vec![Some(MuscleCommand::F32(1.0))],
            vec![None],
        ],
        "the first tick yields 0.5, the second halts with 1.0, the third has no instance"
    );
}
