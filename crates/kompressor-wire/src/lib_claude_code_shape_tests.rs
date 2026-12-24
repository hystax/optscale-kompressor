use super::*;
use kompressor_engine::EngineOptions;
use kompressor_engine::messages::{RequestOptions, compress_messages};

/// End to end on the shape that produced no compression at all.
///
/// Claude Code marks `block[0]` of its final message and puts the tool
/// output after it. Under a message-granular floor the whole message was
/// withheld and the request removed nothing; the recorded outcome was
/// `prefix_frozen` and the measurement was zero.
#[test]
fn the_shape_that_used_to_compress_nothing_now_compresses() {
    let log = (0..400)
        .map(|i| {
            format!(
                "2026-09-25T10:{:02}:{:02}Z INFO [req-{i:05}] handled /api/v2/items/{} in {}ms",
                i / 60,
                i % 60,
                i % 7,
                i % 40
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut body = serde_json::json!({
      "model": "claude-sonnet-4-5",
      "messages": [
        {"role": "user", "content": [{"type": "text", "text": "earlier turn"}]},
        {"role": "user", "content": [
          {"type": "text", "text": "cached context", "cache_control": {"type": "ephemeral"}},
          {"type": "tool_result", "tool_use_id": "t1", "content": log}
        ]}
      ]
    });

    let walker = walker_for(ApiFamily::AnthropicMessages);
    let mut walk = walker.walk(&body).expect("known shape");
    let options = EngineOptions::default();
    let mut refs = options.collector();
    let stats = compress_messages(
        &mut walk.messages,
        &options,
        &RequestOptions {
            frozen_message_count: walk.frozen_message_count,
            ..Default::default()
        },
        &mut refs,
    );
    assert!(
        stats.chars_out < stats.chars_in,
        "the tool result after the breakpoint has to compress: {} -> {}",
        stats.chars_in,
        stats.chars_out
    );
    assert_eq!(walker.apply(&mut body, &walk), 1, "one slot rewritten");
    assert_eq!(
        body["messages"][1]["content"][0]["text"],
        serde_json::json!("cached context"),
        "and the cached block is byte-identical"
    );
}
