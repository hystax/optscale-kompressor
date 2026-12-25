use super::*;
use serde_json::json;

#[test]
fn a_cache_route_is_named_only_where_the_client_named_none() {
    let mut body = json!({"model": "gpt-5.5", "input": "hi"});
    assert!(name_cache_route(&mut body, 0xabc));
    assert_eq!(body[KEY_FIELD], "kmp-0000000000000abc");
    assert!(!name_cache_route(&mut body, 0xdef), "now it has one");

    let mut empty = json!({"prompt_cache_key": ""});
    assert!(name_cache_route(&mut empty, 1), "an empty key is no key");
    let mut own = json!({"prompt_cache_key": "codex-session"});
    assert!(!name_cache_route(&mut own, 1));
    assert_eq!(own[KEY_FIELD], "codex-session");
    assert!(!name_cache_route(&mut json!([]), 1));
}

/// Each field is refused on its own: an upstream that will not take the
/// cache key keeps the retention it did accept.
#[test]
fn a_refusal_takes_out_only_the_field_it_names() {
    let rejections = Arc::new(Rejections::default());
    let guard = Guard::new(rejections.clone(), "openai", "gpt-5.5", 1 << 20)
        .for_fields(vec![FIELD, KEY_FIELD]);
    let body = Bytes::from(
        json!({"model": "gpt-5.5", "prompt_cache_retention": "24h",
               "prompt_cache_key": "kmp-1", "input": "hi"})
        .to_string(),
    );
    assert!(
        guard.strip(&body, BodyEncoding::Identity).is_none(),
        "nothing refused yet"
    );
    assert!(!guard.refuse_named(br#"{"error":{"message":"Invalid 'temperature'."}}"#));
    assert!(
        guard.refuse_named(br#"{"error":{"message":"Unknown parameter: 'prompt_cache_key'."}}"#)
    );
    assert!(guard.refused());
    assert!(rejections.refused_field("openai", "gpt-5.5", KEY_FIELD));
    assert!(
        !rejections.refused("openai", "gpt-5.5"),
        "retention was not named"
    );
    let stripped = guard.strip(&body, BodyEncoding::Identity).unwrap();
    let value: Value = serde_json::from_slice(&stripped).unwrap();
    assert!(value.get(KEY_FIELD).is_none());
    assert_eq!(value[FIELD], "24h");
}

#[test]
fn only_the_documented_models_and_their_snapshots_are_asked() {
    for model in [
        "gpt-5.5",
        "gpt-5",
        "gpt-5-codex",
        "gpt-5.1-codex-mini",
        "gpt-4.1",
        "gpt-4.1-2025-04-14",
        "openai/gpt-5.5",
    ] {
        assert!(model_supported(model), "{model}");
    }
    for model in [
        "gpt-5.6",
        "gpt-5.6-2026-10-01",
        "gpt-5-mini",
        "gpt-5.5-turbo",
        "gpt-4o",
        "o3",
        "",
        "claude-opus-5-5",
    ] {
        assert!(!model_supported(model), "{model}");
    }
}

#[test]
fn only_openais_own_api_is_asked() {
    assert!(upstream_is_openai("openai", "http://127.0.0.1:9"));
    assert!(upstream_is_openai("mine", "https://api.openai.com"));
    assert!(upstream_is_openai("mine", "https://API.openai.com:443"));
    assert!(!upstream_is_openai(
        "codex-desktop-chatgpt",
        "https://chatgpt.com"
    ));
    assert!(!upstream_is_openai("opencode-zen", "https://opencode.ai"));
    assert!(!upstream_is_openai(
        "gateway",
        "http://api.openai.com.example"
    ));
}

#[test]
fn a_retention_the_client_named_is_kept() {
    let mut body = json!({"model": "gpt-5.5", "input": []});
    assert!(extend(&mut body));
    assert_eq!(body[FIELD], EXTENDED);
    let mut theirs = json!({"model": "gpt-5.5", FIELD: "in_memory"});
    assert!(!extend(&mut theirs));
    assert_eq!(theirs[FIELD], "in_memory");
    assert!(!extend(&mut json!([1, 2])));
}

#[test]
fn a_refused_field_comes_back_out_in_the_body_s_own_coding() {
    let body = json!({"model": "gpt-5.5", "input": "hi", FIELD: EXTENDED});
    let plain = Bytes::from(serde_json::to_vec(&body).unwrap());
    let stripped = strip(&plain, BodyEncoding::Identity, 1 << 20).unwrap();
    let value: Value = serde_json::from_slice(&stripped).unwrap();
    assert!(value.get(FIELD).is_none());
    assert_eq!(value["input"], "hi");

    let zstd = BodyEncoding::Zstd.encode(&plain).unwrap();
    let stripped = strip(&zstd, BodyEncoding::Zstd, 1 << 20).unwrap();
    let decoded = BodyEncoding::Zstd.decode(&stripped, 1 << 20).unwrap();
    let value: Value = serde_json::from_slice(&decoded).unwrap();
    assert!(value.get(FIELD).is_none());

    let without = Bytes::from_static(br#"{"model":"gpt-5.5"}"#);
    assert!(strip(&without, BodyEncoding::Identity, 1 << 20).is_none());
}

#[test]
fn a_refusal_is_remembered_per_upstream_and_model() {
    let rejections = Arc::new(Rejections::default());
    let guard = Guard::new(rejections.clone(), "openai", "gpt-5.5", 1 << 20);
    assert!(!guard.refused());
    guard.refuse();
    assert!(guard.refused());
    assert!(rejections.refused("openai", "gpt-5.5"));
    assert!(!rejections.refused("openai", "gpt-5.4"));
    assert!(!rejections.refused("other", "gpt-5.5"));
    assert!(names_field(
        br#"{"error":{"message":"Unknown parameter: 'prompt_cache_retention'."}}"#
    ));
    assert!(!names_field(
        br#"{"error":{"message":"max_output_tokens too small"}}"#
    ));
}
