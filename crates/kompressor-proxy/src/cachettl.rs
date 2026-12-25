//! Asking Anthropic for one-hour cache entries instead of the default five
//! minutes.
//!
//! The rewrite touches `cache_control` only where the Messages API reads it:
//! the request's top level, `system` blocks, tool definitions, message content
//! blocks and the blocks nested in a `tool_result`. Nowhere else. A
//! `cache_control` key inside a `tool_use` input is the agent's own data — an
//! agent editing API client code writes exactly that — and changing it would
//! rewrite the conversation, not the request.
//!
//! Every marker in the request is upgraded, not some of them. The API requires
//! longer-lived entries to come before shorter ones, and rejects a request
//! whose top-level automatic marker and an explicit marker on the last block
//! disagree; one TTL for the whole request satisfies both rules by
//! construction. The markers themselves are not part of any cache key, so the
//! prefix the provider already holds is still read.

use serde_json::{Map, Value};

/// The TTL value this module writes.
const ONE_HOUR: &str = "1h";

/// Upgrade every `cache_control` marker the Messages API reads to one hour.
/// Returns how many it changed; zero leaves the body byte-identical.
pub(crate) fn extend_cache_ttl(body: &mut Value) -> usize {
    let Some(object) = body.as_object_mut() else {
        return 0;
    };
    let mut changed = upgrade(object);
    if let Some(Value::Array(blocks)) = object.get_mut("system") {
        changed += blocks.iter_mut().map(upgrade_block).sum::<usize>();
    }
    if let Some(Value::Array(tools)) = object.get_mut("tools") {
        changed += tools.iter_mut().map(upgrade_block).sum::<usize>();
    }
    if let Some(Value::Array(messages)) = object.get_mut("messages") {
        for message in messages {
            if let Some(Value::Array(blocks)) = message.get_mut("content") {
                for block in blocks {
                    changed += upgrade_block(block);
                    // A tool result carries blocks of its own; its `content`
                    // is the only nested place a marker is read.
                    if block.get("type").and_then(Value::as_str) == Some("tool_result")
                        && let Some(Value::Array(inner)) = block.get_mut("content")
                    {
                        changed += inner.iter_mut().map(upgrade_block).sum::<usize>();
                    }
                }
            }
        }
    }
    changed
}

/// Whether the body carries a `cache_control` marker anywhere the Messages
/// API reads one — the same places [`extend_cache_ttl`] looks. A body without
/// one writes nothing to the provider's cache, so there is nothing to read
/// back or keep warm.
pub(crate) fn marks_cache(body: &Value) -> bool {
    any_marker(body, &|_| true)
}

/// Whether any marker in the body leaves its entry on the default five-minute
/// lifetime -- the only kind a keep-warm ping does anything for.
///
/// False for a body whose every marker asks for an hour, whoever wrote them.
/// Keep-warm used to skip only the requests this proxy had upgraded itself;
/// a client that asks for `"ttl": "1h"` on its own markers was pinged every
/// few minutes all the same, each ping a read of the whole prefix to refresh
/// entries with most of an hour left on them. The API wants longer lifetimes
/// before shorter ones, so a five-minute marker anywhere means the end of the
/// prefix is on five minutes.
pub(crate) fn marks_five_minutes(body: &Value) -> bool {
    any_marker(body, &|marker| {
        marker.get("ttl").and_then(Value::as_str) != Some(ONE_HOUR)
    })
}

/// Whether a `cache_control` marker that `wanted` accepts sits anywhere the
/// Messages API reads one.
fn any_marker(body: &Value, wanted: &dyn Fn(&Value) -> bool) -> bool {
    let marked = |block: &Value| -> bool {
        block
            .get("cache_control")
            .is_some_and(|marker| !marker.is_null() && wanted(marker))
    };
    let Some(object) = body.as_object() else {
        return false;
    };
    let blocks = |value: Option<&Value>| -> bool {
        value
            .and_then(Value::as_array)
            .is_some_and(|blocks| blocks.iter().any(marked))
    };
    marked(body)
        || blocks(object.get("system"))
        || blocks(object.get("tools"))
        || object
            .get("messages")
            .and_then(Value::as_array)
            .is_some_and(|messages| {
                messages.iter().any(|message| {
                    message
                        .get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|content| {
                            content.iter().any(|block| {
                                marked(block)
                                    || (block.get("type").and_then(Value::as_str)
                                        == Some("tool_result")
                                        && blocks(block.get("content")))
                            })
                        })
                })
            })
}

fn upgrade_block(block: &mut Value) -> usize {
    block.as_object_mut().map_or(0, upgrade)
}

/// Upgrade the marker on one object, if it carries an ephemeral one.
fn upgrade(object: &mut Map<String, Value>) -> usize {
    let Some(Value::Object(marker)) = object.get_mut("cache_control") else {
        return 0;
    };
    if marker.get("type").and_then(Value::as_str) != Some("ephemeral")
        || marker.get("ttl").and_then(Value::as_str) == Some(ONE_HOUR)
    {
        return 0;
    }
    marker.insert("ttl".to_string(), Value::String(ONE_HOUR.to_string()));
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_marker_the_api_reads_asks_for_an_hour() {
        let mut body = json!({
            "cache_control": {"type": "ephemeral"},
            "system": [{"type": "text", "text": "rules", "cache_control": {"type": "ephemeral"}}],
            "tools": [{"name": "Bash", "input_schema": {}, "cache_control": {"type": "ephemeral", "ttl": "5m"}}],
            "messages": [
                {"role": "user", "content": "plain"},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t", "content": [
                        {"type": "text", "text": "out", "cache_control": {"type": "ephemeral"}}
                    ]},
                    {"type": "text", "text": "next", "cache_control": {"type": "ephemeral"}}
                ]}
            ]
        });
        assert_eq!(extend_cache_ttl(&mut body), 5);
        for marker in [
            &body["cache_control"],
            &body["system"][0]["cache_control"],
            &body["tools"][0]["cache_control"],
            &body["messages"][1]["content"][0]["content"][0]["cache_control"],
            &body["messages"][1]["content"][1]["cache_control"],
        ] {
            assert_eq!(marker["ttl"], "1h", "{marker}");
        }
        assert_eq!(
            extend_cache_ttl(&mut body),
            0,
            "already an hour: nothing to change"
        );
    }

    #[test]
    fn the_agents_own_data_is_never_rewritten() {
        // An agent writing API client code puts `cache_control` in a tool
        // input. That is conversation content, not a marker.
        let mut body = json!({"messages": [{"role": "assistant", "content": [
            {"type": "tool_use", "id": "t", "name": "Write",
             "input": {"content": {"cache_control": {"type": "ephemeral"}}}}
        ]}]});
        let before = body.clone();
        assert_eq!(extend_cache_ttl(&mut body), 0);
        assert_eq!(body, before);
    }

    #[test]
    fn a_marker_is_found_wherever_the_api_reads_one() {
        let text = |marker: Value| json!({"type": "text", "text": "x", "cache_control": marker});
        let mark = json!({"type": "ephemeral"});
        for body in [
            json!({"cache_control": mark, "messages": []}),
            json!({"system": [text(mark.clone())], "messages": []}),
            json!({"tools": [{"name": "Bash", "input_schema": {}, "cache_control": mark}]}),
            json!({"messages": [{"role": "user", "content": [text(mark.clone())]}]}),
            json!({"messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t", "content": [text(mark.clone())]}
            ]}]}),
        ] {
            assert!(marks_cache(&body), "{body}");
        }
    }

    #[test]
    fn a_body_the_api_reads_no_marker_in_is_unmarked() {
        for body in [
            json!({"system": "plain", "messages": [{"role": "user", "content": "hi"}]}),
            json!({"system": [{"type": "text", "text": "x", "cache_control": null}]}),
            // The agent's own data and a schema property, not markers.
            json!({"messages": [{"role": "assistant", "content": [
                {"type": "tool_use", "id": "t", "name": "Write",
                 "input": {"content": {"cache_control": {"type": "ephemeral"}}}}
            ]}]}),
            json!({"tools": [{"name": "Api", "input_schema": {"properties": {
                "cache_control": {"type": "object"}
            }}}]}),
            json!([1, 2]),
        ] {
            assert!(!marks_cache(&body), "{body}");
        }
    }

    #[test]
    fn a_body_with_no_markers_is_left_alone() {
        let mut body = json!({"messages": [{"role": "user", "content": "hi"}]});
        assert_eq!(extend_cache_ttl(&mut body), 0);
        let mut not_an_object = json!([1, 2]);
        assert_eq!(extend_cache_ttl(&mut not_an_object), 0);
    }

    #[test]
    fn a_body_marked_for_an_hour_throughout_has_nothing_on_five_minutes() {
        let hour = json!({"type": "ephemeral", "ttl": "1h"});
        let short = json!({"type": "ephemeral"});
        let body = |system: &Value, last: &Value| {
            json!({
                "system": [{"type": "text", "text": "rules", "cache_control": system}],
                "messages": [{"role": "user", "content": [
                    {"type": "text", "text": "hi", "cache_control": last}
                ]}],
            })
        };
        assert!(!marks_five_minutes(&body(&hour, &hour)));
        // Mixed: the hour-long head needs nothing, the five-minute tail does.
        assert!(marks_five_minutes(&body(&hour, &short)));
        assert!(marks_five_minutes(&body(
            &short,
            &json!({"type": "ephemeral", "ttl": "5m"})
        )));
        // No marker at all marks nothing, on any lifetime.
        assert!(!marks_five_minutes(&json!({"messages": []})));
        assert!(marks_cache(&body(&hour, &hour)));
    }
}
