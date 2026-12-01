//! The manifest is the assembler's only view of the body; a typo here must fail
//! at build time, not produce a silently wrong action.

use cyberspine_manifest::{
    ManifestError, MuscleType, Name, Rig, RigError, RigTable, SensorKind, from_json,
};

const GOOD: &str = r#"{
  "rig": { "name": "live2d-standard", "version": 1 },
  "muscles": [
    {"name": "mouth_open", "type": "f32"},
    {"name": "use_slot", "type": "i32"},
    {"name": "equip", "type": "string"}
  ],
  "sensors_f": ["blink_speed"],
  "sensors_i": ["gaze_lock"]
}"#;

fn muscles(names: &str) -> String {
    format!(
        r#"{{ "rig": {{ "name": "r", "version": 1 }}, "muscles": {names}, "sensors_f": [], "sensors_i": [] }}"#
    )
}

fn f32_muscles(names: &str) -> String {
    let entries: Vec<String> = names
        .split(',')
        .map(|name| format!(r#"{{"name": "{name}", "type": "f32"}}"#))
        .collect();
    muscles(&format!("[{}]", entries.join(", ")))
}

fn n(text: &str) -> Name {
    Name::new(text).expect("test fixture name")
}

#[test]
fn a_well_formed_manifest_parses_in_order() {
    let manifest = from_json(GOOD).expect("valid manifest");
    let rig = &manifest.rig;

    assert_eq!(&*rig.name, "live2d-standard");
    assert_eq!(rig.version, 1);
    assert_eq!(
        rig.muscles
            .iter()
            .map(|muscle| (&*muscle.name, muscle.ty))
            .collect::<Vec<(&str, MuscleType)>>(),
        [
            ("mouth_open", MuscleType::F32),
            ("use_slot", MuscleType::I32),
            ("equip", MuscleType::String),
        ]
    );
    assert_eq!(
        rig.sensors_f.iter().map(|n| &**n).collect::<Vec<&str>>(),
        ["blink_speed"]
    );
    assert_eq!(
        rig.sensors_i.iter().map(|n| &**n).collect::<Vec<&str>>(),
        ["gaze_lock"]
    );
}

#[test]
fn the_manifest_and_the_code_build_the_same_fingerprint() {
    let from_file = from_json(GOOD).expect("valid manifest").rig;
    let in_code = Rig::new("live2d-standard", 1)
        .muscle_f(n("mouth_open"))
        .muscle_i(n("use_slot"))
        .muscle_s(n("equip"))
        .sensor_f(n("blink_speed"))
        .sensor_i(n("gaze_lock"));

    assert_eq!(from_file.fingerprint(), in_code.fingerprint());
}

#[test]
fn a_sensor_list_expands_in_place() {
    let text = r#"{
      "rig": { "name": "r", "version": 1 },
      "muscles": [],
      "sensors_f": [],
      "sensors_i": ["x", {"name": "slot", "len": 3}, "y"]
    }"#;
    let manifest = from_json(text).expect("valid manifest");

    assert_eq!(
        manifest
            .rig
            .sensors_i
            .iter()
            .map(|n| &**n)
            .collect::<Vec<&str>>(),
        ["x", "slot_0", "slot_1", "slot_2", "y"]
    );
    assert_eq!(manifest.sensor_lists.len(), 1);
    assert_eq!(manifest.sensor_lists[0].name.as_str(), "slot");
    assert_eq!(manifest.sensor_lists[0].len, 3);
    assert_eq!(manifest.sensor_lists[0].kind, SensorKind::I32);
}

#[test]
fn a_list_longer_than_the_cap_is_refused() {
    let text = r#"{
      "rig": { "name": "r", "version": 1 },
      "muscles": [],
      "sensors_f": [{"name": "x", "len": 0}],
      "sensors_i": []
    }"#;
    assert!(matches!(
        from_json(text),
        Err(ManifestError::ListLength { .. })
    ));
}

#[test]
fn a_name_may_not_appear_twice_across_tables() {
    let text = f32_muscles("mouth_open,mouth_open");
    match from_json(&text) {
        Err(ManifestError::Rig(RigError::DuplicateName {
            table: RigTable::Muscles,
            index: 1,
            name,
        })) => assert_eq!(name.as_str(), "mouth_open"),
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn a_muscle_type_is_required() {
    let text = muscles(r#"[{"name": "m"}]"#);
    assert!(matches!(from_json(&text), Err(ManifestError::Json(_))));
}

#[test]
fn an_unknown_muscle_type_is_refused() {
    let text = muscles(r#"[{"name": "m", "type": "f64"}]"#);
    assert!(matches!(from_json(&text), Err(ManifestError::Json(_))));
}

#[test]
fn the_old_string_muscle_form_is_refused() {
    let text = muscles(r#"["m0"]"#);
    assert!(matches!(from_json(&text), Err(ManifestError::Json(_))));
}

#[test]
fn the_builtin_sensor_names_are_reserved() {
    for name in ["dt", "tick"] {
        let text = f32_muscles(name);
        assert!(
            matches!(
                from_json(&text),
                Err(ManifestError::Rig(RigError::ReservedName { .. }))
            ),
            "{name} must be reserved"
        );
    }
}

#[test]
fn a_register_spelling_is_not_a_name() {
    let text = f32_muscles("f3");
    assert!(matches!(
        from_json(&text),
        Err(ManifestError::Rig(RigError::ReservedName { .. }))
    ));
}

#[test]
fn a_name_that_is_not_an_identifier_is_refused() {
    for bad in ["9lives", "with-dash", "with space", "café"] {
        let text = f32_muscles(bad);
        match from_json(&text) {
            Err(ManifestError::Rig(RigError::InvalidName {
                table: RigTable::Muscles,
                index: 0,
                name,
            })) => assert_eq!(&*name, bad),
            other => panic!("{bad:?} was not refused as a non-identifier: {other:?}"),
        }
    }
}

#[test]
fn an_unknown_field_is_refused() {
    let text = r#"{
      "rig": { "name": "r", "version": 1 },
      "muscles": [], "sensors_f": [], "sensors_i": [],
      "layer": 3
    }"#;
    assert!(matches!(from_json(text), Err(ManifestError::Json(_))));
}

#[test]
fn an_empty_rig_name_is_refused() {
    let text = r#"{
      "rig": { "name": "", "version": 1 },
      "muscles": [], "sensors_f": [], "sensors_i": []
    }"#;
    assert!(matches!(
        from_json(text),
        Err(ManifestError::Rig(RigError::EmptyName))
    ));
}

#[test]
fn a_broken_document_reports_json() {
    assert!(matches!(from_json("{"), Err(ManifestError::Json(_))));
}
