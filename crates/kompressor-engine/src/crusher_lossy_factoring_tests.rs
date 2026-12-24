use super::*;
use crate::types::Mode;

fn lossy() -> EngineOptions {
    EngineOptions {
        mode: Mode::Aggressive,
        min_compress_chars: 1,
        ..Default::default()
    }
}

fn run(input: &str, opts: &EngineOptions) -> Option<String> {
    let mut refs = opts.collector();
    crush_json(input, opts, &Context::for_role("tool"), &mut refs)
}

/// The map-of-records shape of an API index or a config dump: the reason
/// this exists at all, since sampling cannot touch it and it repeats every
/// record's key names once per entry.
fn map_of_records(count: usize) -> String {
    let entries: Vec<String> = (0..count)
        .map(|i| {
            format!(
                r#""user_{i}":{{"name":"n{i}","age":{},"city":"lisbon"}}"#,
                20 + i % 40
            )
        })
        .collect();
    format!("{{{}}}", entries.join(","))
}

#[test]
fn a_map_of_records_now_compresses_in_a_lossy_mode() {
    let input = map_of_records(40);
    let without = EngineOptions {
        enable_lossy_key_factoring: false,
        ..lossy()
    };
    assert!(
        run(&input, &without).is_none(),
        "this is the gap: sampling has nothing to take from a map"
    );
    let out = run(&input, &lossy()).expect("factoring claims it");
    assert!(out.contains("\"__cols__\""));
    assert!(out.chars().count() < input.chars().count() * 7 / 10);
}

#[test]
fn factoring_a_lossy_payload_loses_nothing() {
    let input = map_of_records(12);
    let out = run(&input, &lossy()).expect("factoring claims it");
    let envelope: serde_json::Value = serde_json::from_str(&out).unwrap();
    let keys = envelope["__keys__"].as_array().unwrap();
    let cols: Vec<&str> = envelope["__cols__"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    let rows = envelope["__rows__"].as_array().unwrap();

    let mut restored = serde_json::Map::new();
    for (key, row) in keys.iter().zip(rows) {
        let mut record = serde_json::Map::new();
        for (col, value) in cols.iter().zip(row.as_array().unwrap()) {
            record.insert((*col).to_string(), value.clone());
        }
        restored.insert(
            key.as_str().unwrap().to_string(),
            serde_json::Value::Object(record),
        );
    }
    let original: serde_json::Value = serde_json::from_str(&input).unwrap();
    assert_eq!(
        serde_json::Value::Object(restored),
        original,
        "the envelope reconstructs the input exactly"
    );
}

#[test]
fn arrays_are_left_to_the_sampler() {
    // A long array is sampled, and a short one is deliberately kept whole;
    // factoring either would rewrite bytes for a decision nobody made.
    let items: Vec<String> = (0..80)
        .map(|i| format!(r#"{{"id":{i},"status":"ok","ms":{}}}"#, i % 7))
        .collect();
    let long = format!("[{}]", items.join(","));
    let out = run(&long, &lossy()).expect("sampling claims it");
    assert!(out.contains("similar items omitted"), "sampling still ran");
    assert!(!out.contains("\"__cols__\""), "the sampler owns arrays");

    let short = format!("[{}]", items[..4].join(","));
    assert!(
        run(&short, &lossy()).is_none(),
        "a short array stays exactly as it arrived"
    );
}

#[test]
fn a_record_map_nested_inside_an_array_still_factors() {
    let input = format!(r#"[{{"index":{}}}]"#, map_of_records(20));
    let out = run(&input, &lossy()).expect("the nested map factors");
    assert!(out.contains("\"__cols__\""));
    assert!(out.starts_with('['), "the array itself is untouched");
}

#[test]
fn an_envelope_shaped_input_stays_unambiguous_in_a_lossy_mode() {
    // Left bare, this object would read as an envelope and a consumer
    // reversing it would get different data back.
    let input = format!(
        r#"{{"payload":{{"__cols__":["a","b"],"__rows__":[[1,2]]}},"index":{}}}"#,
        map_of_records(10)
    );
    let out = run(&input, &lossy()).expect("the index factors");
    assert!(
        out.contains("__literal__"),
        "the ambiguous shape is escaped"
    );
}

#[test]
fn the_flag_off_leaves_map_shaped_json_uncompressed() {
    let input = map_of_records(40);
    let off = EngineOptions {
        enable_lossy_key_factoring: false,
        ..lossy()
    };
    assert!(run(&input, &off).is_none());
}
