use super::pull::next_chunk;
use super::*;
use crate::tool::RETRIEVE_TOOL_NAME;
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use serde_json::json;

fn relay(family: ApiFamily) -> StreamRelay {
    StreamRelay {
        outbound: Outbound::new(
            reqwest::Client::new().into(),
            http::Method::POST,
            "http://127.0.0.1:1/unused".into(),
            http::HeaderMap::new(),
            Bytes::new(),
            crate::bodycodec::BodyEncoding::Identity,
        ),
        family,
        retriever: None,
        budget: Budget::new(3, 16384),
        buffer_limit: 262144,
        hold_ceiling: 64 * 1024 * 1024,
        buffer_timeout: Duration::ZERO,
        intercept_limit: 1048576,
        intercept_timeout: Duration::from_secs(90),
        keepalive: Duration::ZERO,
        content_grace: 0,
        strip_usage: false,
        failopen: Arc::new(FailOpen::default()),
        log_payloads: false,
        capture: None,
    }
}

async fn read(
    family: ApiFamily,
    bytes: &'static str,
    intercept: bool,
) -> (RoundEnd, Vec<ClientChunk>) {
    let relay = relay(family);
    let mut stream: BoxStream<'static, reqwest::Result<Bytes>> = Box::pin(
        futures_util::stream::iter(vec![Ok(Bytes::from_static(bytes.as_bytes()))]),
    );
    let (tx, mut rx) = tokio::sync::mpsc::channel(32);
    let result = relay
        .read_round(&mut stream, &tx, 0, &json!({}), intercept)
        .await;
    drop(tx);
    let mut chunks = Vec::new();
    while let Some(chunk) = rx.recv().await {
        chunks.push(chunk);
    }
    (result, chunks)
}

/// One chunk per frame, as a provider streams them.
fn per_frame(body: &str) -> Vec<reqwest::Result<Bytes>> {
    body.split_inclusive("\n\n")
        .map(|frame| Ok(Bytes::from(frame.to_string())))
        .collect()
}

async fn relayed(family: ApiFamily, body: &str) -> String {
    let relay = relay(family);
    let mut stream: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::iter(per_frame(body)));
    let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
    let _ = relay
        .read_round(&mut stream, &tx, 0, &json!({}), false)
        .await;
    drop(tx);
    let mut out = Vec::new();
    while let Some(chunk) = rx.recv().await {
        out.extend_from_slice(&chunk.expect("no relay error"));
    }
    String::from_utf8(out).unwrap()
}

/// With no retriever this request never offered the tool: execution is the
/// client's (`retrieve_execution = "client"`), or the client declares the
/// tool itself. A call to `optscale_kompressor_retrieve` in the stream is
/// then the client's own, and the relay must pass it through untouched.
///
/// The passthrough branch already knew this. The hand-over did not: it
/// dropped the frame that opens the call, let the argument frames through
/// orphaned, and rewrote the stop reason to say no tool had been called —
/// so the client never ran the retrieval the model was waiting on.
#[tokio::test]
async fn a_retrieve_call_the_client_owns_is_relayed_untouched_on_anthropic() {
    let body = concat!(
        "event: message_start\n",
        r#"data: {"type":"message_start","message":{"id":"m","usage":{"input_tokens":1}}}"#,
        "\n\n",
        "event: content_block_start\n",
        r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"optscale_kompressor_retrieve","input":{}}}"#,
        "\n\n",
        "event: content_block_delta\n",
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"ref\":\"k_AbC123dEf456\"}"}}"#,
        "\n\n",
        "event: content_block_stop\n",
        r#"data: {"type":"content_block_stop","index":0}"#,
        "\n\n",
        "event: message_delta\n",
        r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}"#,
        "\n\n",
        "event: message_stop\n",
        r#"data: {"type":"message_stop"}"#,
        "\n\n",
    );
    assert_eq!(relayed(ApiFamily::AnthropicMessages, body).await, body);
}

#[tokio::test]
async fn a_retrieve_call_the_client_owns_is_relayed_untouched_on_chat() {
    let body = concat!(
        r#"data: {"choices":[{"index":0,"finish_reason":null,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"optscale_kompressor_retrieve","arguments":""}}]}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"index":0,"finish_reason":null,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"ref\":\"k_AbC123dEf456\"}"}}]}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"index":0,"finish_reason":"tool_calls","delta":{}}]}"#,
        "\n\n",
        "data: [DONE]\n\n",
    );
    assert_eq!(relayed(ApiFamily::OpenAiChat, body).await, body);
}

#[tokio::test]
async fn a_retrieve_call_the_client_owns_is_relayed_untouched_on_responses() {
    let body = concat!(
        "event: response.output_item.added\n",
        r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"optscale_kompressor_retrieve","arguments":""}}"#,
        "\n\n",
        "event: response.function_call_arguments.delta\n",
        r#"data: {"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":0,"delta":"{\"ref\":\"k_AbC123dEf456\"}"}"#,
        "\n\n",
        "event: response.output_item.done\n",
        r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"optscale_kompressor_retrieve","arguments":"{\"ref\":\"k_AbC123dEf456\"}"}}"#,
        "\n\n",
        "event: response.completed\n",
        r#"data: {"type":"response.completed","response":{"id":"r","status":"completed","output":[{"type":"function_call","id":"fc_1","call_id":"c1","name":"optscale_kompressor_retrieve","arguments":"{\"ref\":\"k_AbC123dEf456\"}"}]}}"#,
        "\n\n",
    );
    assert_eq!(relayed(ApiFamily::OpenAiResponses, body).await, body);
}

/// `proxy.stream_keepalive = 0` means no keepalive. It used to mean a
/// keepalive comment on every pass of a loop that never slept.
#[tokio::test]
async fn a_zero_keepalive_sends_no_keepalive() {
    let mut idle: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::pending());
    let (tx, mut rx) = tokio::sync::mpsc::channel(1024);
    let pulled = tokio::time::timeout(
        Duration::from_millis(60),
        next_chunk(&mut idle, &tx, Duration::ZERO, true, false, None),
    )
    .await;
    assert!(pulled.is_err(), "an idle upstream is waited on, not polled");
    let mut beats = 0;
    while rx.try_recv().is_ok() {
        beats += 1;
    }
    assert_eq!(beats, 0, "{beats} keepalive comments were written");
}

/// With an interval, the beat still arrives.
#[tokio::test]
async fn a_positive_keepalive_still_beats() {
    let mut idle: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::pending());
    let (tx, mut rx) = tokio::sync::mpsc::channel(1024);
    let _ = tokio::time::timeout(
        Duration::from_millis(80),
        next_chunk(&mut idle, &tx, Duration::from_millis(10), true, false, None),
    )
    .await;
    assert!(
        rx.try_recv().is_ok(),
        "no keepalive in 80 ms at a 10 ms interval"
    );
}

/// The live failure: mimo-v2.6-flash through OpenCode Go reasoned for
/// ~2,800 tokens, one ~340-byte frame each, then asked for twelve
/// retrievals. Charged by frame, the reasoning passed the 256 KiB deciding
/// window long before the first call, the relay went passthrough, and the
/// calls were filtered out of a turn the client then saw end with no call.
#[tokio::test]
async fn a_long_reasoning_preamble_does_not_cost_the_turn_its_retrieval() {
    let mut body = String::new();
    let reasoning = r#"data: {"id":"gen-1794081028-OPVLLOYGiYK3D4vKE2eI","object":"chat.completion.chunk","created":1794081028,"model":"mimo-v2.6-flash","choices":[{"index":0,"finish_reason":null,"delta":{"role":"assistant","content":"","reasoning":" tok","reasoning_details":[{"type":"reasoning.text","text":" tok","format":"unknown","index":0}]}}]}"#;
    for _ in 0..3000 {
        body.push_str(reasoning);
        body.push_str("\n\n");
    }
    assert!(
        body.len() > 2 * 262144 && body.len() < 1048576 * 2,
        "the premise: well past the deciding window and the intercept limit as frames"
    );
    body.push_str(concat!(
        r#"data: {"choices":[{"index":0,"finish_reason":null,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"optscale_kompressor_retrieve","arguments":"{\"ref\":\"k_AbC123dEf456\"}"}}]}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"index":0,"finish_reason":"tool_calls","delta":{}}]}"#,
        "\n\n",
        "data: [DONE]\n\n",
    ));
    let relay = relay(ApiFamily::OpenAiChat);
    let mut stream: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::iter(per_frame(&body)));
    let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
    let end = relay
        .read_round(&mut stream, &tx, 0, &json!({}), true)
        .await;
    drop(tx);
    let mut forwarded = 0usize;
    while let Some(chunk) = rx.recv().await {
        if chunk.is_ok_and(|bytes| !bytes.starts_with(b":")) {
            forwarded += 1;
        }
    }
    assert!(
        matches!(end, RoundEnd::Intercepted { .. }),
        "the turn is ours and must be intercepted"
    );
    assert_eq!(
        forwarded, 0,
        "nothing of an intercepted round reaches the client"
    );
}

#[tokio::test]
async fn reasoning_without_interception_keeps_the_frame_byte_limit() {
    for (family, reasoning) in [
        (
            ApiFamily::OpenAiChat,
            "data: {\"choices\":[{\"delta\":{\"reasoning\":\"x\"}}]}\n\n",
        ),
        (
            ApiFamily::OpenAiResponses,
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"x\"}\n\n",
        ),
        (
            ApiFamily::AnthropicMessages,
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"x\"}}\n\n",
        ),
    ] {
        let mut relay = relay(family);
        relay.buffer_limit = 128;
        relay.keepalive = Duration::from_secs(60);
        let body = reasoning.repeat(10);
        assert!(body.len() > relay.buffer_limit);
        // Keep the upstream open to verify forwarding before EOF.
        let mut stream: BoxStream<'static, reqwest::Result<Bytes>> = Box::pin(
            futures_util::stream::iter(per_frame(&body)).chain(futures_util::stream::pending()),
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let hidden = json!({});
        tokio::select! {
            _ = relay.read_round(&mut stream, &tx, 0, &hidden, false) => {
                panic!("the upstream is still open");
            }
            received = tokio::time::timeout(Duration::from_secs(1), rx.recv()) => {
                let bytes = received
                    .expect("reasoning must be forwarded at the frame byte limit")
                    .expect("the relay must keep its sender open")
                    .expect("reasoning must be forwarded successfully");
                assert_eq!(bytes.as_ref(), reasoning.as_bytes());
            }
        }
    }
}

/// Two ways a Chat turn can still say `tool_calls` after the relay took
/// our call out of it in passthrough: the finish reason arriving in the
/// same frame as the call or in a frame of its own. opencode treats the first as a tool turn
/// with no tool to run and ends the session.
#[tokio::test]
async fn a_passthrough_turn_that_lost_our_call_never_ends_on_tool_calls() {
    for coalesced in [false, true] {
        let mut body = String::from(
            "data: {\"choices\":[{\"index\":0,\"finish_reason\":null,\"delta\":{\"content\":\"Let me retrieve it:\"}}]}\n\n",
        );
        let call = r#"{"index":0,"id":"call_1","type":"function","function":{"name":"optscale_kompressor_retrieve","arguments":"{\"ref\":\"k_AbC123dEf456\"}"}}"#;
        if coalesced {
            body.push_str(&format!(
                "data: {{\"choices\":[{{\"index\":0,\"finish_reason\":\"tool_calls\",\"delta\":{{\"tool_calls\":[{call}]}}}}]}}\n\n"
            ));
        } else {
            body.push_str(&format!(
                "data: {{\"choices\":[{{\"index\":0,\"finish_reason\":null,\"delta\":{{\"tool_calls\":[{call}]}}}}]}}\n\n"
            ));
            body.push_str("data: {\"choices\":[{\"index\":0,\"finish_reason\":\"tool_calls\",\"delta\":{}}]}\n\n");
        }
        body.push_str("data: [DONE]\n\n");
        let mut relay = relay(ApiFamily::OpenAiChat);
        relay.retriever = Some(crate::retrieve::tests::retriever());
        let mut stream: BoxStream<'static, reqwest::Result<Bytes>> =
            Box::pin(futures_util::stream::iter(per_frame(&body)));
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        // content_grace is 0 in `relay`, so the first sentence hands the
        // turn over and the call arrives in passthrough.
        let _ = relay
            .read_round(&mut stream, &tx, 0, &json!({}), true)
            .await;
        drop(tx);
        let mut seen = String::new();
        while let Some(chunk) = rx.recv().await {
            seen.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
        }
        assert!(
            !seen.contains("optscale_kompressor_retrieve"),
            "coalesced={coalesced}: our call reached the client: {seen}"
        );
        assert!(
            !seen.contains("\"tool_calls\""),
            "coalesced={coalesced}: the client was told the turn called a tool: {seen}"
        );
    }
}

/// The other direction: a call of the client's that starts after the
/// hand-over is the client's turn, and must still end on `tool_calls`
/// with ours removed from the same frame.
#[tokio::test]
async fn a_client_call_after_hand_over_keeps_its_tool_calls_ending() {
    let ours = r#"{"index":0,"id":"call_1","type":"function","function":{"name":"optscale_kompressor_retrieve","arguments":"{}"}}"#;
    let theirs = r#"{"index":1,"id":"call_2","type":"function","function":{"name":"bash","arguments":"{}"}}"#;
    let body = format!(
        "data: {{\"choices\":[{{\"index\":0,\"finish_reason\":null,\"delta\":{{\"content\":\"Two things:\"}}}}]}}\n\n\
             data: {{\"choices\":[{{\"index\":0,\"finish_reason\":null,\"delta\":{{\"tool_calls\":[{ours}]}}}}]}}\n\n\
             data: {{\"choices\":[{{\"index\":0,\"finish_reason\":\"tool_calls\",\"delta\":{{\"tool_calls\":[{theirs}]}}}}]}}\n\n\
             data: [DONE]\n\n"
    );
    let mut relay = relay(ApiFamily::OpenAiChat);
    relay.retriever = Some(crate::retrieve::tests::retriever());
    let mut stream: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::iter(per_frame(&body)));
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let _ = relay
        .read_round(&mut stream, &tx, 0, &json!({}), true)
        .await;
    drop(tx);
    let mut seen = String::new();
    while let Some(chunk) = rx.recv().await {
        seen.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
    }
    assert!(!seen.contains("optscale_kompressor_retrieve"), "{seen}");
    assert!(seen.contains("\"bash\""), "{seen}");
    assert!(seen.contains("\"finish_reason\":\"tool_calls\""), "{seen}");
}

/// Relay `body` with a retriever and the shipped content grace, one frame
/// a chunk, and return the data of every frame the client was sent.
async fn seen_with(family: ApiFamily, body: &str, relay: StreamRelay) -> Vec<Value> {
    let mut relay = relay;
    relay.retriever = Some(crate::retrieve::tests::retriever());
    let mut stream: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::iter(per_frame(body)));
    let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
    let _ = relay
        .read_round(&mut stream, &tx, 0, &json!({}), true)
        .await;
    drop(tx);
    let mut seen = Vec::new();
    while let Some(chunk) = rx.recv().await {
        let text = String::from_utf8(chunk.unwrap().to_vec()).unwrap();
        assert!(!text.contains(RETRIEVE_TOOL_NAME), "{family:?}: {text}");
        seen.extend(
            text.lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .filter_map(|data| serde_json::from_str(data).ok()),
        );
    }
    seen
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| match event["type"].as_str() {
            Some(kind) => format!("event: {kind}\ndata: {event}\n\n"),
            None => format!("data: {event}\n\n"),
        })
        .collect()
}

#[tokio::test]
async fn complete_events_in_one_chunk_do_not_trip_the_pending_limit() {
    let mut relay = relay(ApiFamily::OpenAiChat);
    relay.buffer_limit = 128;
    let body = sse(&[
        json!({"choices":[{"delta":{"reasoning":"x"}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":RETRIEVE_TOOL_NAME}}]}}]}),
        json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
    ]);
    assert!(body.len() > relay.buffer_limit);
    let mut stream: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::iter([Ok(Bytes::from(body))]));
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let end = relay
        .read_round(&mut stream, &tx, 0, &json!({}), true)
        .await;
    assert!(matches!(end, RoundEnd::Intercepted { .. }));
}

#[tokio::test]
async fn splitting_a_call_frame_does_not_end_interception() {
    let mut relay = relay(ApiFamily::OpenAiChat);
    relay.buffer_limit = 64;
    let body = sse(&[
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":RETRIEVE_TOOL_NAME}}]}}]}),
        json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
    ]);
    for split in [1, 65, body.len() - 1] {
        let mut stream: BoxStream<'static, reqwest::Result<Bytes>> =
            Box::pin(futures_util::stream::iter([
                Ok(Bytes::copy_from_slice(&body.as_bytes()[..split])),
                Ok(Bytes::copy_from_slice(&body.as_bytes()[split..])),
            ]));
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let end = relay
            .read_round(&mut stream, &tx, 0, &json!({}), true)
            .await;
        assert!(
            matches!(end, RoundEnd::Intercepted { .. }),
            "split at {split}"
        );
    }
}

#[tokio::test]
async fn unfinished_event_is_bounded_even_after_hand_over() {
    let mut relay = relay(ApiFamily::OpenAiChat);
    relay.hold_ceiling = 128;
    let mut stream: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::iter([
            Ok(Bytes::from_static(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
            )),
            Ok(Bytes::from("x".repeat(129))),
        ]));
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let end = relay
        .read_round(&mut stream, &tx, 0, &json!({}), true)
        .await;
    assert!(matches!(end, RoundEnd::Failed(detail) if detail.contains("max_body_bytes")));
}

#[tokio::test]
async fn chat_choices_keep_independent_calls_and_endings() {
    let family = ApiFamily::OpenAiChat;
    let body = sse(&[
        json!({"choices":[
            {"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":RETRIEVE_TOOL_NAME}}]}},
            {"index":1,"delta":{"tool_calls":[{"index":0,"function":{"name":"Read"}}]}}
        ]}),
        json!({"choices":[{"index":1,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"},
                          {"index":1,"delta":{},"finish_reason":"tool_calls"}]}),
    ]);
    let seen = seen_with(family, &body, relay(family)).await;
    assert_eq!(
        seen[0]["choices"][1]["delta"]["tool_calls"][0]["function"]["name"],
        "Read"
    );
    assert_eq!(
        seen[1]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
        "{}"
    );
    assert_eq!(seen[2]["choices"][0]["finish_reason"], "stop");
    assert_eq!(seen[2]["choices"][1]["finish_reason"], "tool_calls");
}

#[tokio::test]
async fn chat_filters_a_final_delta_without_a_blank_line() {
    let family = ApiFamily::OpenAiChat;
    let body = sse(&[
        json!({"choices":[{"delta":{"content":"Here"}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":RETRIEVE_TOOL_NAME}}]},"finish_reason":"tool_calls"}]}),
    ]);
    let seen = seen_with(family, body.trim_end(), relay(family)).await;
    assert_eq!(seen[1]["choices"][0]["finish_reason"], "stop");
}

#[tokio::test]
async fn repeated_retrieve_frames_cannot_skip_the_interception_limit() {
    let family = ApiFamily::OpenAiChat;
    let mut relay = relay(family);
    relay.intercept_limit = 150;
    let call = |i| json!({"choices":[{"delta":{"tool_calls":[{"index":i,"function":{"name":RETRIEVE_TOOL_NAME}}]}}]});
    let body = sse(&[
        call(0),
        call(1),
        json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
    ]);
    let seen = seen_with(family, &body, relay).await;
    assert_eq!(seen[0]["choices"][0]["finish_reason"], "stop");
}

/// The frames of one Anthropic tool call.
fn anthropic_call(index: u64, name: &str) -> Vec<Value> {
    vec![
        json!({"type": "content_block_start", "index": index, "content_block":
            {"type": "tool_use", "id": format!("toolu_{index}"), "name": name, "input": {}}}),
        json!({"type": "content_block_delta", "index": index,
            "delta": {"type": "input_json_delta", "partial_json": "{}"}}),
        json!({"type": "content_block_stop", "index": index}),
    ]
}

fn anthropic_turn(parts: &[Vec<Value>]) -> String {
    let mut events = vec![json!({"type": "message_start", "message": {"id": "m", "usage": {}}})];
    events.extend(parts.iter().flatten().cloned());
    events.push(
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
        "usage": {"output_tokens": 5}}),
    );
    events.push(json!({"type": "message_stop"}));
    sse(&events)
}

/// A call of the client's keeps the turn a tool turn wherever ours was
/// taken out, and the blocks left are numbered as if ours had never been.
#[tokio::test]
async fn an_anthropic_turn_without_our_call_is_whole_for_the_client() {
    let text = |text: String| {
        vec![
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": text}}),
            json!({"type": "content_block_stop", "index": 0}),
        ]
    };
    let ours = |index| anthropic_call(index, RETRIEVE_TOOL_NAME);
    let read = |index| anthropic_call(index, "Read");
    let long = "x".repeat(8_200);
    // (what it is, the turn, the interception limit, blocks the client sees)
    let cases = [
        ("held, ours first", vec![ours(0), read(1)], 1 << 20, 1),
        (
            "held, ours between",
            vec![read(0), ours(1), read(2)],
            1 << 20,
            2,
        ),
        (
            "handed over on text, ours first",
            vec![text(long.clone()), ours(1), read(2)],
            1 << 20,
            2,
        ),
        (
            "handed over on text, theirs first",
            vec![text(long), read(1), ours(2)],
            1 << 20,
            2,
        ),
        ("handed over inside our call", vec![ours(0), read(1)], 1, 1),
    ];
    for (what, parts, limit, blocks) in cases {
        let mut relay = relay(ApiFamily::AnthropicMessages);
        relay.content_grace = 8_192;
        relay.intercept_limit = limit;
        let body = anthropic_turn(&parts);
        let seen = seen_with(ApiFamily::AnthropicMessages, &body, relay).await;
        for kind in ["content_block_start", "content_block_stop"] {
            let indices: Vec<u64> = seen
                .iter()
                .filter(|event| event["type"] == kind)
                .map(|event| event["index"].as_u64().unwrap())
                .collect();
            assert_eq!(indices, (0..blocks).collect::<Vec<_>>(), "{what}: {kind}");
        }
        let ending = seen
            .iter()
            .find(|event| event["type"] == "message_delta")
            .unwrap();
        assert_eq!(ending["delta"]["stop_reason"], "tool_use", "{what}");
    }
    // With nothing of the client's in it, the turn still ends as an answer.
    let body = anthropic_turn(&[text("x".repeat(8_200)), ours(1)]);
    let mut relay = relay(ApiFamily::AnthropicMessages);
    relay.content_grace = 8_192;
    let seen = seen_with(ApiFamily::AnthropicMessages, &body, relay).await;
    let ending = seen
        .iter()
        .find(|event| event["type"] == "message_delta")
        .unwrap();
    assert_eq!(ending["delta"]["stop_reason"], "end_turn");
}

#[tokio::test]
async fn a_responses_turn_without_our_call_has_no_gap() {
    let call = |index: u64, name: &str| {
        let item = json!({"type": "function_call", "id": format!("fc_{index}"),
            "call_id": format!("c{index}"), "name": name, "arguments": "{}"});
        vec![
            json!({"type": "response.output_item.added", "output_index": index, "item": item}),
            json!({"type": "response.function_call_arguments.delta",
                "item_id": format!("fc_{index}"), "output_index": index, "delta": "{}"}),
            json!({"type": "response.output_item.done", "output_index": index, "item": item}),
        ]
    };
    let mut events = call(0, RETRIEVE_TOOL_NAME);
    events.extend(call(1, "shell"));
    let output: Vec<Value> = [&events[2], &events[5]].map(|e| e["item"].clone()).into();
    events.push(json!({"type": "response.completed",
        "response": {"id": "r", "status": "completed", "output": output}}));
    let relay = relay(ApiFamily::OpenAiResponses);
    let seen = seen_with(ApiFamily::OpenAiResponses, &sse(&events), relay).await;
    assert_eq!(seen.len(), 4);
    for event in &seen[..3] {
        assert_eq!(event["output_index"], 0, "{event}");
    }
    assert_eq!(seen[3]["response"]["output"][0]["name"], "shell");
}

#[tokio::test]
async fn a_chat_turn_without_our_call_has_no_gap() {
    let delta = |delta: Value, reason: Value| json!({"choices": [{"index": 0, "finish_reason": reason, "delta": delta}]});
    let call = |index: u64, name: &str| {
        json!({"index": index, "id": format!("call_{index}"), "type": "function",
            "function": {"name": name, "arguments": ""}})
    };
    for coalesced in [false, true] {
        let mut events = if coalesced {
            vec![delta(
                json!({"tool_calls": [call(0, RETRIEVE_TOOL_NAME), call(1, "bash")]}),
                Value::Null,
            )]
        } else {
            vec![
                delta(
                    json!({"tool_calls": [call(0, RETRIEVE_TOOL_NAME)]}),
                    Value::Null,
                ),
                delta(json!({"tool_calls": [call(1, "bash")]}), Value::Null),
            ]
        };
        events.push(delta(
            json!({"tool_calls": [{"index": 1, "function": {"arguments": "{}"}}]}),
            Value::Null,
        ));
        events.push(delta(json!({}), json!("tool_calls")));
        let body = sse(&events) + "data: [DONE]\n\n";
        let relay = relay(ApiFamily::OpenAiChat);
        let seen = seen_with(ApiFamily::OpenAiChat, &body, relay).await;
        let indices: Vec<&Value> = seen
            .iter()
            .filter_map(|event| event.pointer("/choices/0/delta/tool_calls/0/index"))
            .collect();
        assert_eq!(indices, [&json!(0), &json!(0)], "coalesced={coalesced}");
        assert_eq!(
            seen.last().unwrap()["choices"][0]["finish_reason"],
            "tool_calls"
        );
    }
}

/// The next round is sent the turn the provider streamed, not a summary.
#[test]
fn a_streamed_chat_turn_goes_back_with_all_it_said() {
    let mut turn = StreamTurn::new(ApiFamily::OpenAiChat);
    for delta in [
        json!({"role": "assistant", "content": "Look", "reasoning_content": "hm",
            "reasoning_details": [{"type": "reasoning.text", "index": 0, "text": "h"}]}),
        json!({"content": "ing", "reasoning_content": "m",
            "reasoning_details": [
                {"type": "reasoning.text", "index": 0, "text": "m", "signature": "sig"}]}),
        json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
            "extra_content": {"google": {"thought_signature": "s"}},
            "function": {"name": RETRIEVE_TOOL_NAME, "arguments": "{"}}]}),
        json!({"tool_calls": [{"index": 0, "id": "",
            "function": {"name": "", "arguments": "}"}}]}),
    ] {
        turn.observe_value(&json!({"choices": [{"index": 0, "delta": delta}]}));
    }
    assert_eq!(turn.calls()[0].id, "call_1");
    assert_eq!(
        turn.as_response()["choices"][0]["message"],
        json!({
            "role": "assistant",
            "content": "Looking",
            "reasoning_content": "hmm",
            "reasoning_details": [
                {"type": "reasoning.text", "index": 0, "text": "hm", "signature": "sig"}],
            "tool_calls": [{"id": "call_1", "type": "function",
                "function": {"name": RETRIEVE_TOOL_NAME, "arguments": "{}"},
                "extra_content": {"google": {"thought_signature": "s"}}}],
        })
    );
}

/// A tool the provider runs streams its input as a call does, and is none.
#[test]
fn a_server_tool_beside_our_call_is_not_a_call() {
    let mut turn = StreamTurn::new(ApiFamily::AnthropicMessages);
    let search = json!({"type": "server_tool_use", "id": "srv_1", "name": "web_search",
        "input": {}});
    for event in [
        json!({"type": "content_block_start", "index": 0, "content_block": search}),
        json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": "{\"query\":"}}),
        json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": "\"q\"}"}}),
        json!({"type": "content_block_stop", "index": 0}),
    ]
    .iter()
    .chain(&anthropic_call(1, RETRIEVE_TOOL_NAME))
    {
        turn.observe_value(event);
    }
    assert_eq!(turn.calls().len(), 1);
    let content = turn.as_response()["content"].clone();
    assert_eq!(content.as_array().unwrap().len(), 2, "{content}");
    assert_eq!(content[0]["input"], json!({"query": "q"}));
    assert_eq!(content[1]["name"], RETRIEVE_TOOL_NAME);
}

/// The frames glm-5.3-flash sent on a failed sweep, verbatim but for the
/// envelope: narration and the opening of our call in one delta, then the
/// arguments together with the finish reason.
#[tokio::test]
async fn a_retrieve_call_sharing_a_frame_with_text_is_still_intercepted() {
    let body = concat!(
        r#"data: {"choices":[{"index":0,"finish_reason":null,"delta":{"role":"assistant","content":""}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"index":0,"finish_reason":null,"delta":{"content":"I'll fetch it back"}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"index":0,"finish_reason":null,"delta":{"content":" `ledger.py` cat):","tool_calls":[{"index":0,"id":"chatcmpl-tool-a436","type":"function","function":{"name":"optscale_kompressor_retrieve"}}]}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"index":0,"finish_reason":"tool_calls","delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"ref\": \"k_6gyy63I122i1\"}"}}]}}]}"#,
        "\n\n",
        "data: [DONE]\n\n",
    );
    let mut relay = relay(ApiFamily::OpenAiChat);
    relay.content_grace = 8192;
    let mut stream: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::iter(per_frame(body)));
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let end = relay
        .read_round(&mut stream, &tx, 0, &json!({}), true)
        .await;
    drop(tx);
    let mut forwarded = 0usize;
    while let Some(chunk) = rx.recv().await {
        if chunk.is_ok_and(|bytes| !bytes.starts_with(b":")) {
            forwarded += 1;
        }
    }
    let RoundEnd::Intercepted { turn, .. } = end else {
        panic!("the turn is ours and must be intercepted");
    };
    let calls = turn.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, RETRIEVE_TOOL_NAME);
    assert!(
        calls[0].arguments.to_string().contains("k_6gyy63I122i1"),
        "the arguments were recorded: {:?}",
        calls[0].arguments
    );
    assert_eq!(forwarded, 0);
}

#[tokio::test]
async fn the_hold_ceiling_still_bounds_what_reasoning_really_holds() {
    let mut body = String::new();
    let reasoning =
        r#"data: {"choices":[{"index":0,"finish_reason":null,"delta":{"reasoning":"x"}}]}"#;
    for _ in 0..200 {
        body.push_str(reasoning);
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    let mut relay = relay(ApiFamily::OpenAiChat);
    relay.hold_ceiling = 4096;
    let mut stream: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::iter(per_frame(&body)));
    let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
    let end = relay
        .read_round(&mut stream, &tx, 0, &json!({}), true)
        .await;
    drop(tx);
    let mut forwarded = 0usize;
    while let Some(chunk) = rx.recv().await {
        if chunk.is_ok_and(|bytes| !bytes.starts_with(b":")) {
            forwarded += 1;
        }
    }
    assert!(matches!(end, RoundEnd::Finished { .. }));
    assert!(
        forwarded > 0,
        "past the ceiling the turn is relayed, not held"
    );
}

#[tokio::test]
async fn eof_after_partial_text_is_not_success() {
    let (end, chunks) = read(ApiFamily::AnthropicMessages,
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n", false).await;
    assert!(matches!(end, RoundEnd::Failed(ref detail) if detail.contains("terminal event")));
    assert!(chunks.iter().any(Result::is_ok));
    assert!(chunks.last().unwrap().is_err());
}

#[tokio::test]
async fn partial_retrieval_must_not_be_executed_at_eof() {
    let (end, chunks) = read(ApiFamily::AnthropicMessages,
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call\",\"name\":\"optscale_kompressor_retrieve\",\"input\":{}}}\n\n", true).await;
    assert!(matches!(end, RoundEnd::Failed(_)));
    assert!(chunks.last().unwrap().is_err());
}

#[tokio::test]
async fn chat_eof_requires_all_observed_choices_to_finish() {
    let (end, chunks) = read(
        ApiFamily::OpenAiChat,
        concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[{\"index\":1,\"delta\":{\"content\":\"partial\"}}]}\n\n"
        ),
        false,
    )
    .await;
    assert!(matches!(end, RoundEnd::Failed(_)));
    assert!(chunks.last().unwrap().is_err());
    let (end, _) = read(ApiFamily::OpenAiChat, concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"},{\"index\":1,\"delta\":{}}]}\n\n",
        "data: {\"choices\":[{\"index\":1,\"delta\":{},\"finish_reason\":\"stop\"}]}"
    ), false).await;
    assert!(matches!(end, RoundEnd::Finished { .. }));
}

#[tokio::test]
async fn an_unfinished_chat_choice_is_not_success() {
    let (end, chunks) = read(
        ApiFamily::OpenAiChat,
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n",
        false,
    )
    .await;
    assert!(matches!(end, RoundEnd::Failed(ref detail) if detail.contains("terminal event")));
    assert!(chunks.last().unwrap().is_err());
}

#[tokio::test]
async fn protocol_terminals_finish_even_without_final_blank_line() {
    for (family, bytes) in [
        (
            ApiFamily::AnthropicMessages,
            "data: {\"type\":\"message_stop\"}",
        ),
        (
            ApiFamily::OpenAiResponses,
            "data: {\"type\":\"response.completed\"}",
        ),
        (
            ApiFamily::OpenAiResponses,
            "data: {\"type\":\"response.incomplete\"}",
        ),
        (ApiFamily::OpenAiChat, "data: [DONE]"),
        // An OpenAI-compatible server that never sends `[DONE]`.
        (
            ApiFamily::OpenAiChat,
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}",
        ),
    ] {
        let (end, chunks) = read(family, bytes, false).await;
        assert!(matches!(end, RoundEnd::Finished { .. }));
        assert!(chunks.iter().all(Result::is_ok));
    }
}

#[tokio::test]
async fn provider_error_is_forwarded_and_recorded_as_failure() {
    let bytes = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"overloaded\"}}\n\n";
    let (end, chunks) = read(ApiFamily::AnthropicMessages, bytes, false).await;
    assert!(matches!(end, RoundEnd::Failed(ref detail) if detail.contains("provider error")));
    assert_eq!(chunks[0].as_ref().unwrap().as_ref(), bytes.as_bytes());
}
