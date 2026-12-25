use super::*;

#[test]
fn the_default_mode_is_recoverable() {
    assert_eq!(EngineOptions::default().mode, Mode::Recoverable);
}

/// Every field a request may override has to land. The patch accepts
/// unknown keys nowhere, so a field that is declared but not applied is
/// the one way an override can be silently dropped — which is what
/// happened to `enable_line_gutter` and `max_line_chars`.
///
/// Driven from the serialised shapes so a field added to the patch later
/// is covered without anyone remembering to extend this test.
#[test]
fn every_field_of_a_patch_lands_in_the_merged_options() {
    use serde_json::{Value, json};
    let defaults = serde_json::to_value(EngineOptions::default()).unwrap();
    let fields = serde_json::to_value(EngineOptionsPatch::default()).unwrap();
    let fields = fields.as_object().unwrap();
    assert!(
        fields.len() > 30,
        "the patch lost its fields: {}",
        fields.len()
    );
    for name in fields.keys() {
        let default = defaults
            .get(name)
            .unwrap_or_else(|| panic!("{name} is in the patch but not in the options"));
        let (sent, expected): (Value, Value) = match (name.as_str(), default) {
            ("mode", _) => (json!("aggressive"), json!("aggressive")),
            ("token_guard", _) => (json!("tokens"), json!("tokens")),
            ("protected_roles", _) => (json!("critic"), json!(["critic"])),
            (_, Value::Bool(b)) => (json!(!b), json!(!b)),
            (_, Value::Number(n)) => {
                let v = n.as_u64().expect("an unsigned knob") + 7;
                (json!(v), json!(v))
            }
            (_, other) => panic!("{name}: no way to vary a {other:?}"),
        };
        assert_ne!(
            &expected, default,
            "{name}: the probe must differ from the default"
        );
        let patch: EngineOptionsPatch =
            serde_json::from_value(json!({ name.as_str(): sent })).unwrap();
        let merged = serde_json::to_value(EngineOptions::default().merged(&patch)).unwrap();
        assert_eq!(
            merged[name.as_str()],
            expected,
            "{name} was sent and ignored"
        );
        // And nothing else moved.
        for (other, value) in defaults.as_object().unwrap() {
            if other != name {
                assert_eq!(&merged[other.as_str()], value, "{name} changed {other}");
            }
        }
    }
}

#[test]
fn the_model_and_the_instructions_are_protected_by_default() {
    let opts = EngineOptions::default();
    assert!(opts.is_protected_role("assistant"));
    assert!(opts.is_protected_role("System"));
    assert!(opts.is_protected_role("developer"));
    assert!(
        !opts.is_protected_role("user"),
        "harnesses deliver tool output as user"
    );
    assert!(!opts.is_protected_role("tool"));
}

#[test]
fn an_empty_role_override_disables_the_gate() {
    let patch = EngineOptionsPatch {
        protected_roles: Some(String::new()),
        ..Default::default()
    };
    let opts = EngineOptions::default().merged(&patch);
    assert!(opts.protected_roles.is_empty());
    assert!(!opts.is_protected_role("assistant"));
}

#[test]
fn an_override_can_extend_protection() {
    let patch = EngineOptionsPatch {
        protected_roles: Some("assistant, tool".into()),
        ..Default::default()
    };
    let opts = EngineOptions::default().merged(&patch);
    assert!(opts.is_protected_role("tool"));
    assert!(!opts.is_protected_role("system"));
}

#[test]
fn merging_leaves_unset_fields_alone() {
    let base = EngineOptions::default();
    let patch = EngineOptionsPatch {
        max_array_items: Some(40),
        ..Default::default()
    };
    let merged = base.merged(&patch);
    assert_eq!(merged.max_array_items, 40);
    assert_eq!(merged.max_field_chars, base.max_field_chars);
    assert_eq!(merged.mode, base.mode);
}

#[test]
fn a_recoverable_collector_retains_and_the_others_do_not() {
    let mut opts = EngineOptions::default();
    assert!(opts.collector().is_enabled());
    opts.mode = Mode::Aggressive;
    assert!(!opts.collector().is_enabled());
    opts.mode = Mode::Lossless;
    assert!(!opts.collector().is_enabled());
}

#[test]
fn validation_rejects_nonsense() {
    let mut opts = EngineOptions::default();
    assert!(opts.validate().is_ok());
    opts.max_field_chars = 4;
    assert!(opts.validate().is_err());
}
