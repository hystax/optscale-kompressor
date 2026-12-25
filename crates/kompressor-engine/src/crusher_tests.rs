use super::*;
use crate::refs::RefCollector;

fn opts() -> EngineOptions {
    EngineOptions::default()
}

fn ctx() -> Context<'static> {
    Context::for_role("user")
}

fn crush(content: &str, opts: &EngineOptions) -> Option<String> {
    crush_json(content, opts, &ctx(), &mut opts.collector())
}

/// A homogeneous array of `count` request records, one per index.
fn rows(count: usize) -> Vec<Value> {
    (0..count)
        .map(|i| serde_json::json!({"path": format!("/api/item/{i}"), "status": 200, "ms": 10}))
        .collect()
}

fn body(items: Vec<Value>) -> String {
    serde_json::to_string(&Value::Array(items)).unwrap()
}

fn marker_count(text: &str) -> usize {
    text.matches("similar items omitted").count()
}

#[test]
fn a_long_homogeneous_array_is_sampled_behind_exactly_one_marker() {
    let input = body(rows(200));
    let out = crush(&input, &opts()).expect("200 uniform records must compress");
    assert_eq!(marker_count(&out), 1, "one marker, at the first gap: {out}");
    assert!(chars_len(&out) < chars_len(&input) / 2);
    assert!(out.contains("(fields: ms, path, status)"), "got {out}");
}

#[test]
fn a_short_array_is_left_whole() {
    let input = body(rows(4));
    assert_eq!(crush(&input, &opts()), None, "nothing to sample or clip");
}

#[test]
fn a_row_carrying_an_error_string_always_survives() {
    let mut items = rows(200);
    items[97] = serde_json::json!({
        "path": "/api/item/97", "status": 200, "ms": 10,
        "note": "connection refused by upstream"
    });
    let out = crush(&body(items), &opts()).unwrap();
    assert!(out.contains("connection refused by upstream"), "got {out}");
}

#[test]
fn a_non_2xx_status_row_always_survives() {
    let mut items = rows(200);
    items[142] = serde_json::json!({"path": "/api/item/142", "status": 503, "ms": 10});
    let out = crush(&body(items), &opts()).unwrap();
    assert!(out.contains("\"status\":503"), "got {out}");
    // and a 2xx row with no other signal is still eligible for omission
    assert!(marker_count(&out) == 1);
}

#[test]
fn a_numeric_outlier_survives_even_when_it_says_nothing_unusual() {
    let mut items = rows(200);
    items[63] = serde_json::json!({"path": "/api/item/63", "status": 200, "ms": 9000});
    let out = crush(&body(items), &opts()).unwrap();
    assert!(out.contains("9000"), "the slow request is the point: {out}");
}

#[test]
fn a_change_of_shape_is_kept() {
    let mut items = rows(200);
    items[120] = serde_json::json!({"path": "/api/item/120", "status": 200, "elapsed": 10});
    let out = crush(&body(items), &opts()).unwrap();
    assert!(
        out.contains("elapsed"),
        "the schema change is the news: {out}"
    );
}

#[test]
fn a_status_key_outside_the_success_range_is_anomalous_only_for_integers() {
    assert!(is_anomalous(&serde_json::json!({"status": 500})));
    assert!(is_anomalous(&serde_json::json!({"Status_Code": 301})));
    assert!(!is_anomalous(&serde_json::json!({"status": 204})));
    assert!(!is_anomalous(&serde_json::json!({"status": "500"})));
    assert!(!is_anomalous(&serde_json::json!({"status": 500.5})));
    assert!(!is_anomalous(&serde_json::json!({"code": true})));
}

#[test]
fn the_error_score_saturates_at_three_distinct_tokens() {
    let items = vec![
        serde_json::json!({"a": 1}),
        serde_json::json!({"a": "timeout then panic then traceback then fatal"}),
    ];
    let serialized: Vec<String> = items.iter().map(canonical).collect();
    let scores = score_items(&items, &serialized);
    // anomalous (1.0) plus the capped token bonus (0.6)
    assert!((scores[1] - 1.6).abs() < 1e-9, "got {}", scores[1]);
}

#[test]
fn an_oversized_string_is_clipped_on_a_boundary_and_counted_in_code_points() {
    let mut opts = opts();
    opts.enable_nested_routing = false;
    let text = format!("{}{}{}", "é".repeat(200), " ", "é".repeat(199));
    let input = serde_json::to_string(&serde_json::json!({"note": text})).unwrap();
    let out = crush(&input, &opts).unwrap();
    let parsed: Value = serde_json::from_str(&out).unwrap();
    let note = parsed["note"].as_str().unwrap();
    assert!(
        note.starts_with(&format!("{} ", "é".repeat(200))),
        "cut at the space"
    );
    // 400 code points, 799 bytes: the tail count must be the former
    assert!(note.contains("[+199 chars"), "got {note}");
}

#[test]
fn a_clip_with_no_separator_in_range_cuts_exactly_at_the_limit() {
    let mut opts = opts();
    opts.enable_nested_routing = false;
    let text = "x".repeat(600);
    let input = serde_json::to_string(&serde_json::json!({"note": text})).unwrap();
    let out = crush(&input, &opts).unwrap();
    let parsed: Value = serde_json::from_str(&out).unwrap();
    let note = parsed["note"].as_str().unwrap();
    assert!(note.starts_with(&"x".repeat(opts.max_field_chars)));
    assert!(note.contains(&format!("[+{} chars", 600 - opts.max_field_chars)));
}

#[test]
fn a_clip_stashes_the_tail_behind_the_handle_it_advertises() {
    let mut options = opts();
    options.enable_nested_routing = false;
    let text = "x".repeat(600);
    let input = serde_json::to_string(&serde_json::json!({"note": text})).unwrap();
    let mut refs = options.collector();
    let out = crush_json(&input, &options, &ctx(), &mut refs).unwrap();
    assert_eq!(refs.len(), 1);
    let (id, fragment) = &refs.pairs()[0];
    assert!(out.contains(&id.to_string()), "the marker names the handle");
    assert_eq!(chars_len(fragment), 600 - options.max_field_chars);
}

#[test]
fn a_wrapped_log_field_is_compressed_by_its_own_compressor_not_clipped() {
    let mut lines: Vec<String> = (0..300)
        .map(|i| format!("2026-09-15T10:00:00Z INFO  worker {i} handled request ok"))
        .collect();
    lines[250] = "2026-09-15T10:00:00Z ERROR worker exploded on shard 7".to_string();
    let log = lines.join("\n");
    let input = serde_json::to_string(&serde_json::json!({"stdout": log})).unwrap();
    let out = crush(&input, &opts()).unwrap();
    let parsed: Value = serde_json::from_str(&out).unwrap();
    let stdout = parsed["stdout"].as_str().unwrap();
    // A blind clip keeps the first 256 characters and silently drops the
    // rest — including the one line anybody reading this log wants.
    assert!(
        stdout.contains("ERROR worker exploded on shard 7"),
        "got {stdout}"
    );
    assert!(chars_len(stdout) < chars_len(&log));
}

#[test]
fn a_wrapped_config_field_is_folded_rather_than_returned_whole() {
    // The defect, in the shape it was found in. A harness wraps a tool
    // result in a chunk envelope -- `{"chunk_id":…,"output":"<the file>"}`
    // -- so the file arrives as one JSON string value. Nested routing sent
    // a config to `crush_config` bare, which elides values one key at a
    // time: the right reading for a hand-written file and nearly useless
    // on generated output. The whole-message route has always weighed that
    // against a value-normalised fold and shipped the shorter; this path
    // did not, so the same bytes compressed 99.13% as a file and 0.00% as
    // a field. Measured on a live codex sweep, where the field was 72,665
    // characters and 38.8% of everything that survived the run.
    let yaml: String = (0..700)
        .map(|i| {
            format!(
                "service_{i}:\n  image: registry.example.com/app:{}\n  replicas: {}\n  \
                     port: {}\n  env: production\n",
                i % 50,
                i % 5 + 1,
                8000 + i % 50
            )
        })
        .collect();
    let input = serde_json::to_string(&serde_json::json!({
        "chunk_id": "be089d",
        "exit_code": 0,
        "output": yaml,
    }))
    .unwrap();
    let out = crush(&input, &opts()).unwrap();
    let parsed: Value = serde_json::from_str(&out).unwrap();
    let output = parsed["output"].as_str().unwrap();
    assert!(
        chars_len(output) * 2 < chars_len(&yaml),
        "a config field must be folded, not handed back whole: {} -> {}",
        chars_len(&yaml),
        chars_len(output)
    );
    // Folded, not clipped: the fold names what it removed, where a clip
    // would simply stop. Either is recoverable, but only one of them is
    // the right answer for a payload whose own compressor declined.
    assert!(
        output.contains("service_0:"),
        "the fold keeps the lines it did not elide: {output}"
    );

    // And which switch is responsible, so a failure says where to look.
    // Off, this is the behaviour the sweep measured: a structured field
    // whose compressor declined is handed back whole rather than clipped,
    // because a mid-record cut would corrupt it.
    let mut without = opts();
    without.enable_fold_fallback = false;
    assert!(
        crush(&input, &without).is_none(),
        "with the fold fallback off nothing shrinks at all, which is the \
             payload the sweep reported as `0.00% removed, untouched`"
    );
}

/// A compact JSON array the crusher cannot improve on: four records, under
/// the array limit, every string under the field limit — but the whole well
/// over it, so it reaches the crusher as a field that wants clipping.
fn incompressible_payload() -> String {
    let note = |n: &str| {
        format!(
            "the {n} record, whose value is deliberately long enough to matter but still comfortably under the per-field clip threshold"
        )
    };
    serde_json::to_string(&serde_json::json!([
        {"id": "alpha", "note": note("first")},
        {"id": "beta", "note": note("second")},
        {"id": "gamma", "note": note("third")},
        {"id": "delta", "note": note("fourth")}
    ]))
    .unwrap()
}

#[test]
fn a_structured_field_whose_compressor_declines_is_kept_whole_not_truncated() {
    let payload = incompressible_payload();
    assert!(chars_len(&payload) > opts().max_field_chars);
    let input = serde_json::to_string(&serde_json::json!({
        "payload": payload,
        "note": "z".repeat(900),
    }))
    .unwrap();
    let out = crush(&input, &opts()).unwrap();
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        parsed["payload"].as_str().unwrap(),
        payload,
        "truncating valid JSON mid-record is worse than leaving it long"
    );
    assert!(
        parsed["note"].as_str().unwrap().contains("chars"),
        "prose still clips"
    );
}

#[test]
fn a_rejected_nested_attempt_leaves_no_orphan_handles() {
    let input = serde_json::to_string(&serde_json::json!({
        "payload": incompressible_payload(),
        "note": "z".repeat(900),
    }))
    .unwrap();
    let options = opts();
    let mut refs = options.collector();
    let out = crush_json(&input, &options, &ctx(), &mut refs).unwrap();
    assert!(!refs.is_empty(), "the clipped prose does retain its tail");
    for (id, _) in refs.pairs() {
        assert!(
            out.contains(&id.to_string()),
            "handle {id} is in the store with nothing pointing at it"
        );
    }
}

#[test]
fn nested_routing_can_be_switched_off_entirely() {
    let mut options = opts();
    options.enable_nested_routing = false;
    let payload = incompressible_payload();
    let input = serde_json::to_string(&serde_json::json!({"payload": payload})).unwrap();
    let out = crush(&input, &options).unwrap();
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert!(
        parsed["payload"].as_str().unwrap().contains("chars"),
        "with the kill switch on, the pre-feature answer is a clip"
    );
}

// --- lossless ----------------------------------------------------------

fn lossless() -> EngineOptions {
    EngineOptions {
        mode: Mode::Lossless,
        ..EngineOptions::default()
    }
}

/// Reverse every transform the lossless path can emit. Reversibility is the
/// whole claim of the mode, so the tests check it by actually reversing.
fn restore(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(restore).collect()),
        Value::Object(map) => {
            if map.len() == 1
                && let Some(Value::Object(inner)) = map.get(LITERAL_KEY)
            {
                // escaped input: its shape is data, not an envelope
                let mut out = Map::new();
                for (key, item) in inner {
                    out.insert(key.clone(), restore(item));
                }
                return Value::Object(out);
            }
            let cols: Option<Vec<String>> = map.get(COLS_KEY).and_then(|c| {
                c.as_array().map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
            });
            let rows = map.get(ROWS_KEY).and_then(Value::as_array);
            match (cols, rows, map.len()) {
                (Some(cols), Some(rows), 2) => {
                    Value::Array(rows.iter().map(|r| record(r, &cols)).collect())
                }
                (Some(cols), Some(rows), 3) => {
                    let keys = map[KEYS_KEY].as_array().unwrap();
                    let mut out = Map::new();
                    for (key, row) in keys.iter().zip(rows) {
                        out.insert(key.as_str().unwrap().to_string(), record(row, &cols));
                    }
                    Value::Object(out)
                }
                _ => {
                    let mut out = Map::new();
                    for (key, item) in map {
                        out.insert(key.clone(), restore(item));
                    }
                    Value::Object(out)
                }
            }
        }
        other => other.clone(),
    }
}

fn record(row: &Value, cols: &[String]) -> Value {
    let mut out = Map::new();
    for (col, cell) in cols.iter().zip(row.as_array().unwrap()) {
        out.insert(col.clone(), restore(cell));
    }
    Value::Object(out)
}

/// Compared canonically: a factored record's key order is declared by
/// `__cols__`, which is sorted, so records restore with sorted keys. No
/// value, no key and no record is lost, which is what lossless promises —
/// the ordering a caller can actually observe, of the *collection*, is
/// asserted separately by the map test through `__keys__`.
fn assert_reversible(input: &str, out: &str) {
    let before: Value = serde_json::from_str(input).unwrap();
    let after: Value = serde_json::from_str(out).unwrap();
    assert_eq!(
        canonical(&restore(&after)),
        canonical(&before),
        "lossless output did not restore to its input"
    );
}

#[test]
fn lossless_factors_an_array_of_records_and_restores_it_exactly() {
    let input = body(rows(40));
    let out = crush(&input, &lossless()).expect("repeated key names are removable");
    assert!(out.contains("\"__cols__\""));
    assert!(!out.contains("__keys__"), "an array has no keys to carry");
    assert_reversible(&input, &out);
}

#[test]
fn lossless_factors_a_map_of_records_and_restores_its_key_order() {
    let mut map = Map::new();
    for i in 0..12 {
        map.insert(
            format!("resource-{i}"),
            serde_json::json!({"owner": "platform", "region": "eu-west-1", "replicas": i}),
        );
    }
    let input = serde_json::to_string(&Value::Object(map)).unwrap();
    let out = crush(&input, &lossless()).expect("a map of records factors");
    assert!(
        out.contains("\"__keys__\""),
        "key order must be carried: {out}"
    );
    assert_reversible(&input, &out);
    let restored = restore(&serde_json::from_str::<Value>(&out).unwrap());
    let order: Vec<&str> = restored
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        order[0], "resource-0",
        "the map's own order restores exactly"
    );
    assert_eq!(order[11], "resource-11");
}

#[test]
fn lossless_declines_a_map_too_small_for_the_envelope_to_pay_for_itself() {
    let input = r#"{"a":{"x":1},"b":{"x":2}}"#;
    assert_eq!(
        crush(input, &lossless()),
        None,
        "two one-field records cost more in envelope than they save"
    );
}

#[test]
fn lossless_never_clips_and_never_samples() {
    let mut items = rows(120);
    // same key set, so the collection still factors: one record carries a
    // field far past the clip threshold and an array far past the sampling
    // threshold, and neither may lose a byte
    items.push(serde_json::json!({
        "path": "q".repeat(4000), "status": 200, "ms": 10
    }));
    let input = body(items);
    let out = crush(&input, &lossless()).unwrap();
    assert!(!out.contains("omitted"), "nothing may be dropped");
    assert!(!out.contains(" chars"), "nothing may be clipped");
    assert!(!out.contains('…'));
    assert!(out.contains(&"q".repeat(4000)), "the long field is intact");
}

#[test]
fn an_input_shaped_like_an_envelope_is_escaped_so_the_round_trip_still_holds() {
    let input = r#"{"__cols__":["a","b"],"__rows__":[[1,2]]}"#;
    let out = crush_json(input, &lossless(), &ctx(), &mut RefCollector::disabled());
    // the escape is longer than the input, so the never-larger guard wins
    let escaped = match out {
        Some(text) => text,
        None => serde_json::to_string(&crush_lossless(
            serde_json::from_str::<Value>(input).unwrap(),
        ))
        .unwrap(),
    };
    assert!(escaped.starts_with("{\"__literal__\":"), "got {escaped}");
    assert_reversible(input, &escaped);
}

#[test]
fn escaping_an_escape_terminates_after_one_wrap() {
    // `__literal__` is itself a reserved shape, so the wrap the escape just
    // built would qualify for an escape of its own. It does not get one: the
    // wrap is emitted rather than re-examined, so this terminates instead of
    // regressing.
    let input = r#"{"__literal__":{"a":1}}"#;
    let once = crush_lossless(serde_json::from_str::<Value>(input).unwrap());
    let text = serde_json::to_string(&once).unwrap();
    assert_eq!(text, r#"{"__literal__":{"__literal__":{"a":1}}}"#);
    assert_eq!(
        text.matches(LITERAL_KEY).count(),
        2,
        "exactly one wrap added"
    );
    assert_reversible(input, &text);
}

#[test]
fn an_object_holding_an_envelope_key_is_never_factored() {
    let input = r#"{"__keys__":{"a":1,"b":2},"other":{"a":3,"b":4}}"#;
    assert_eq!(
        crush(input, &lossless()),
        None,
        "factoring here would emit an envelope indistinguishable from data"
    );
}

// --- parsing and invariants -------------------------------------------

#[test]
fn ndjson_is_read_as_one_array() {
    let lines: Vec<String> = (0..200)
        .map(|i| format!("{{\"path\":\"/api/item/{i}\",\"status\":200,\"ms\":10}}"))
        .collect();
    let input = lines.join("\n");
    let out = crush(&input, &opts()).expect("200 records compress however they arrive");
    assert!(out.starts_with('['), "the lines become one array: {out}");
    assert_eq!(marker_count(&out), 1);
}

#[test]
fn a_single_json_line_is_not_ndjson() {
    // it would already have parsed as a document; one item means the
    // document attempt failed for another reason
    assert_eq!(parse("{\"a\":1}\ntrailing garbage"), None);
}

#[test]
fn malformed_json_is_left_alone() {
    assert_eq!(crush("{not json at all", &opts()), None);
    assert_eq!(crush("", &opts()), None);
    assert_eq!(
        crush(&"prose that is merely long. ".repeat(80), &opts()),
        None
    );
}

#[test]
fn numeric_literals_keep_their_value_and_precision() {
    let input = format!(
        "{{\"scale\":1e5,\"ratio\":0.1000000000000000005,\"price\":1.50,\"big\":12345678901234567890123,\"note\":\"{}\"}}",
        "z".repeat(900)
    );
    let out = crush(&input, &opts()).unwrap();
    // a normalizing round trip would hand back 100000.0, 0.1 and 1.5 here
    assert!(
        out.contains("\"scale\":1e+5"),
        "magnitude must survive: {out}"
    );
    assert!(
        out.contains("0.1000000000000000005"),
        "precision must survive: {out}"
    );
    assert!(
        out.contains("\"price\":1.50"),
        "trailing zeros must survive: {out}"
    );
    assert!(
        out.contains("12345678901234567890123"),
        "an i64 overflow must survive: {out}"
    );
}

#[test]
fn the_output_is_never_longer_than_the_input() {
    let cases = vec![
        body(rows(200)),
        body(rows(3)),
        r#"{"a":{"x":1},"b":{"x":2}}"#.to_string(),
        r#"{"__cols__":["a"],"__rows__":[[1]]}"#.to_string(),
        r#"[]"#.to_string(),
        r#"{}"#.to_string(),
        r#"null"#.to_string(),
        format!("\"{}\"", "z".repeat(900)),
    ];
    for mode in [Mode::Aggressive, Mode::Recoverable, Mode::Lossless] {
        let options = EngineOptions {
            mode,
            ..EngineOptions::default()
        };
        for case in &cases {
            if let Some(out) = crush(case, &options) {
                assert!(
                    chars_len(&out) < chars_len(case),
                    "{mode} grew a payload: {case} -> {out}"
                );
            }
        }
    }
}

#[test]
fn sampling_is_deterministic_across_runs() {
    let input = body(rows(200));
    let first = crush(&input, &opts()).unwrap();
    for _ in 0..3 {
        assert_eq!(crush(&input, &opts()).unwrap(), first);
    }
}

#[test]
fn the_head_and_tail_of_a_sampled_array_are_both_present() {
    let out = crush(&body(rows(200)), &opts()).unwrap();
    assert!(
        out.contains("/api/item/0"),
        "the first record anchors the head"
    );
    assert!(
        out.contains("/api/item/199"),
        "the last record anchors the tail"
    );
}

#[test]
fn pythons_half_to_even_rounding_is_preserved() {
    // 15 * 0.30 lands exactly on 4.5, where away-from-zero would give 5
    assert_eq!(round_half_even(4.5), 4);
    assert_eq!(round_half_even(5.5), 6);
    assert_eq!(round_half_even(0.3), 0);
    assert_eq!(round_half_even(-1.0), 0);
}
