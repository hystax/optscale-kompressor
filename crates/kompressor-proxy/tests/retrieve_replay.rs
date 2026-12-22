//! `proxy.retrieve_replay`: a fragment the server-side loop fetched stays in
//! the conversation, so the model does not fetch it again on the next turn.
//!
//! The upstream stub plays a model that asks for a handle until the content
//! behind it is in front of it, which is when it can answer. Without replay the
//! fetched content lives only in the hidden round, so every turn asks again.

mod support;

use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, Request, ResponseTemplate};

use support::{Harness, anthropic_body, first_handle, log_payload, proxy_rows};

const ANSWER: &str = "The disk filled at 03:04:17.";

/// Whether the conversation already holds the answer to our retrieve call.
fn answered(body: &str) -> bool {
    body.contains(r#""tool_use_id":"toolu_r1""#)
}

fn asks(handle: &str) -> Value {
    json!({
        "id": "msg_1", "type": "message", "role": "assistant",
        "content": [{"type": "tool_use", "id": "toolu_r1",
                     "name": "optscale_kompressor_retrieve", "input": {"ref": handle}}],
        "stop_reason": "tool_use",
        "usage": {"input_tokens": 1000, "output_tokens": 20}
    })
}

fn answer() -> Value {
    json!({
        "id": "msg_final", "type": "message", "role": "assistant",
        "content": [{"type": "text", "text": ANSWER}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 1200, "output_tokens": 30}
    })
}

async fn mount_model(harness: &Harness) {
    Mock::given(any())
        .respond_with(|request: &Request| {
            let text = String::from_utf8_lossy(&request.body).into_owned();
            // The conversation only: the tool definition carries example
            // handles that no model asks for.
            let conversation = match text.find(r#""tools""#) {
                Some(at) => text[..at].to_string(),
                None => text.clone(),
            };
            match (answered(&text), first_handle(&conversation)) {
                (false, Some(handle)) => ResponseTemplate::new(200).set_body_json(asks(&handle)),
                _ => ResponseTemplate::new(200).set_body_json(answer()),
            }
        })
        .mount(&harness.server)
        .await;
}

fn replaying(on: bool) -> impl FnOnce(&mut kompressor_core::config::Config) {
    move |config| config.proxy.retrieve_replay = on
}

/// The client's history after `turns` answered turns: what Claude Code sends,
/// which holds the answer it was shown and never the hidden round.
fn history(turns: usize) -> Value {
    let mut body = anthropic_body(&log_payload(400));
    let messages = body["messages"].as_array_mut().unwrap();
    for turn in 0..turns {
        messages.push(json!({"role": "assistant", "content": [{"type": "text", "text": ANSWER}]}));
        messages.push(json!({"role": "user", "content": format!("And then? ({turn})")}));
    }
    body
}

fn messages(body: &Value) -> &Vec<Value> {
    body["messages"].as_array().expect("messages")
}

#[tokio::test]
async fn a_fetched_fragment_is_not_fetched_again_on_the_next_turn() {
    let harness = Harness::with(replaying(true)).await;
    mount_model(&harness).await;

    let first = harness.post("/v1/messages", &history(0)).await;
    assert_eq!(first.json()["content"][0]["text"], ANSWER);
    let turn_one = harness.upstream_json().await;
    assert_eq!(turn_one.len(), 2, "turn one fetched once");
    let round = &turn_one[1];

    let second = harness.post("/v1/messages", &history(1)).await;
    assert_eq!(second.json()["content"][0]["text"], ANSWER);
    let upstream = harness.upstream_json().await;
    assert_eq!(
        upstream.len(),
        3,
        "turn two went upstream once: the fragment was already in the conversation"
    );
    let turn_two = messages(&upstream[2]);
    let during_round = messages(round);
    assert_eq!(turn_two.len(), during_round.len() + 2);
    assert_eq!(
        &turn_two[..during_round.len()],
        &during_round[..],
        "turn two opens with exactly what the provider was shown during the round"
    );
    assert_eq!(turn_two[during_round.len()]["content"][0]["text"], ANSWER);
    assert!(
        !second.text().contains("optscale_kompressor_retrieve"),
        "the client still never sees the tool"
    );
}

#[tokio::test]
async fn a_replayed_fragment_is_charged_to_the_turn_that_carries_it() {
    use kompressor_stats::events::Event;

    let harness = Harness::with(replaying(true)).await;
    mount_model(&harness).await;

    harness.post("/v1/messages", &history(0)).await;
    let mut fetched = 0;
    for event in harness.events.drain() {
        match event {
            Event::Retrieval(e) => fetched += e.returned_tokens,
            Event::Replayed { .. } => panic!("nothing to replay on the turn that fetched"),
            _ => {}
        }
    }
    assert!(fetched > 0);

    // Every later turn carries it, so every later turn is charged.
    for turns in 1..=2 {
        harness.post("/v1/messages", &history(turns)).await;
        let events = harness.events.drain();
        let compressed = events
            .iter()
            .position(|event| matches!(event, Event::Optimization(_)))
            .expect("the turn was compressed");
        let Event::Optimization(row) = &events[compressed] else {
            unreachable!()
        };
        let charged: Vec<_> = events[compressed..]
            .iter()
            .filter_map(|event| match event {
                Event::Replayed {
                    request_id, tokens, ..
                } => Some((request_id, *tokens)),
                _ => None,
            })
            .collect();
        assert_eq!(charged.len(), 1, "once, after the row it amends");
        assert_eq!(charged[0].0, &row.request_id);
        assert!(charged[0].1 >= fetched, "at least what the fetch returned");
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Retrieval(_))),
            "and it is not a retrieval"
        );
    }
}

#[tokio::test]
async fn without_the_setting_the_model_asks_again() {
    let harness = Harness::with(replaying(false)).await;
    mount_model(&harness).await;

    harness.post("/v1/messages", &history(0)).await;
    harness.post("/v1/messages", &history(1)).await;
    let upstream = harness.upstream_json().await;
    assert_eq!(upstream.len(), 4, "two turns, a retrieve round each");
    assert_eq!(
        messages(&upstream[2]).len(),
        5,
        "turn two went out as the client sent it"
    );
}

#[tokio::test]
async fn a_later_turn_extends_the_earlier_one_and_reports_no_drift_of_ours() {
    let harness = Harness::with(replaying(true)).await;
    mount_model(&harness).await;

    harness.post("/v1/messages", &history(0)).await;
    harness.post("/v1/messages", &history(1)).await;
    harness.post("/v1/messages", &history(2)).await;
    let upstream = harness.upstream_json().await;
    assert_eq!(upstream.len(), 4, "only turn one needed a round");
    let two = messages(&upstream[2]);
    let three = messages(&upstream[3]);
    assert_eq!(
        &three[..two.len()],
        &two[..],
        "the splice is the same on every later turn, so it is cached like any history"
    );

    let rows = proxy_rows(&harness.events);
    let last = rows
        .last()
        .and_then(|row| row.prefix.as_ref())
        .expect("observed");
    assert!(last.compared, "turn three was compared with turn two");
    assert_eq!(
        last.drift_out & kompressor_stats::context::DRIFT_HISTORY,
        0,
        "an exchange spliced the same way twice is not a change of ours"
    );
}

#[tokio::test]
async fn a_conversation_rewound_past_the_fetch_goes_without() {
    let harness = Harness::with(replaying(true)).await;
    mount_model(&harness).await;

    harness.post("/v1/messages", &history(0)).await;
    // The client edited the message the fetch followed.
    let mut rewound = history(1);
    rewound["messages"][0]["content"] = json!("What went wrong in this other log?");
    harness.post("/v1/messages", &rewound).await;
    let upstream = harness.upstream_json().await;
    assert_eq!(
        messages(&upstream[2]).len(),
        5,
        "nothing spliced into a history that no longer matches"
    );
}

const STREAM_ASKS: &str = concat!(
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":1000,\"output_tokens\":1}}}\n\n",
    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_r1\",\"name\":\"optscale_kompressor_retrieve\",\"input\":{}}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"ref\\\":\\\"HANDLE\\\"}\"}}\n\n",
    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":20}}\n\n",
    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);

const STREAM_ANSWERS: &str = concat!(
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"usage\":{\"input_tokens\":1200,\"output_tokens\":1}}}\n\n",
    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"The disk filled at 03:04:17.\"}}\n\n",
    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":30}}\n\n",
    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);

#[tokio::test]
async fn a_streamed_round_is_replayed_too() {
    let harness = Harness::with(replaying(true)).await;
    Mock::given(any())
        .respond_with(|request: &Request| {
            let text = String::from_utf8_lossy(&request.body).into_owned();
            let conversation = match text.find(r#""tools""#) {
                Some(at) => text[..at].to_string(),
                None => text.clone(),
            };
            let body = match (answered(&text), first_handle(&conversation)) {
                (false, Some(handle)) => STREAM_ASKS.replace("HANDLE", &handle),
                _ => STREAM_ANSWERS.to_string(),
            };
            ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
        })
        .mount(&harness.server)
        .await;
    let streamed = |mut body: Value| {
        body["stream"] = json!(true);
        body
    };

    let first = harness.post("/v1/messages", &streamed(history(0))).await;
    assert!(first.text().contains("The disk filled"), "{}", first.text());
    assert!(!first.text().contains("tool_use"), "{}", first.text());
    let second = harness.post("/v1/messages", &streamed(history(1))).await;
    assert!(
        second.text().contains("The disk filled"),
        "{}",
        second.text()
    );

    let upstream = harness.upstream_json().await;
    assert_eq!(upstream.len(), 3, "turn two needed no round");
    let round = messages(&upstream[1]);
    let turn_two = messages(&upstream[2]);
    assert_eq!(&turn_two[..round.len()], &round[..]);
}

#[tokio::test]
async fn past_the_kept_hashes_a_spliced_history_is_still_not_drift_of_ours() {
    // The drift comparison keeps one hash per message for the first 256 and a
    // chain past them, marked where the previous request ended. Spliced
    // messages make the outgoing count differ from the client's, so the chain
    // has to be marked at the previous *outgoing* count.
    let harness = Harness::with(replaying(true)).await;
    mount_model(&harness).await;

    harness.post("/v1/messages", &history(0)).await;
    harness.post("/v1/messages", &history(140)).await;
    harness.post("/v1/messages", &history(141)).await;
    let upstream = harness.upstream_json().await;
    assert_eq!(upstream.len(), 4, "only turn one needed a round");
    assert!(messages(&upstream[3]).len() > 256);

    let rows = proxy_rows(&harness.events);
    let last = rows
        .last()
        .and_then(|row| row.prefix.as_ref())
        .expect("observed");
    assert!(last.compared);
    assert_eq!(
        last.drift_out & kompressor_stats::context::DRIFT_HISTORY,
        0,
        "drift_out {:#x}",
        last.drift_out
    );
}
