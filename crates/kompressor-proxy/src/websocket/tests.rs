use super::frame::{newest_turn_text, observe_upstream};
use super::*;
use crate::piggyback::Piggyback;
use http::header::HeaderMap;
use std::sync::Mutex;

#[test]
fn the_newest_turn_is_the_query_not_the_whole_frame() {
    // The first frame of a codex session is ~67 KB, nearly all of it the
    // `additional_tools` item: a namespace tree whose `exec` member carries
    // a 27 KB description. Reading that as the turn's text would make every
    // query match every fragment, and restore the lot.
    let frame = serde_json::json!({
        "type": "response.create",
        "input": [
            {"type": "additional_tools", "role": "developer", "tools": [{
                "type": "namespace", "name": "functions", "description": "",
                "tools": [{"type": "custom", "name": "exec",
                           "description": "Run JavaScript code to orchestrate tool calls"}],
            }]},
            {"type": "message", "role": "user",
             "content": [{"type": "input_text", "text": "what does reconcile_07 do"}]},
        ],
    });
    let text = newest_turn_text(&frame);
    assert!(
        text.contains("reconcile_07"),
        "the turn is the text: {text:?}"
    );
    assert!(
        !text.contains("JavaScript"),
        "a tool description is not something the model asked: {text:?}"
    );
}

#[test]
fn only_a_delta_frame_feeds_the_connection_state() {
    let piggyback = Mutex::new(Piggyback::default());
    let id = kompressor_engine::refs::ref_for("a fragment");
    piggyback.lock().unwrap().note_elided(std::iter::once(id));

    // The handle appears in a frame that is not a delta — a completed item
    // being echoed, say. The model has not said anything new.
    observe_upstream(
        &serde_json::json!({"type": "response.output_item.done",
                            "delta": format!("ref:{id}")})
        .to_string(),
        &piggyback,
    );
    assert!(piggyback.lock().unwrap().take_pending().is_empty());

    observe_upstream(
        &serde_json::json!({"type": "response.output_text.delta",
                            "delta": format!("I need ref:{id}")})
        .to_string(),
        &piggyback,
    );
    assert_eq!(piggyback.lock().unwrap().take_pending(), vec![id]);
}

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(value).unwrap(),
        );
    }
    map
}

#[test]
fn an_upgrade_is_recognised_however_the_client_spells_it() {
    assert!(is_upgrade(&headers(&[
        ("connection", "Upgrade"),
        ("upgrade", "websocket")
    ])));
    // The case this proxy actually meets: `Connection` is a list, and a
    // client that also wants keep-alive sends both tokens.
    assert!(is_upgrade(&headers(&[
        ("connection", "keep-alive, Upgrade"),
        ("upgrade", "WebSocket")
    ])));
}

#[test]
fn an_ordinary_request_is_not_mistaken_for_one() {
    assert!(!is_upgrade(&headers(&[("connection", "keep-alive")])));
    // Half a handshake is not a handshake. Relaying on `upgrade` alone
    // would hijack any request carrying the header for another protocol.
    assert!(!is_upgrade(&headers(&[("upgrade", "websocket")])));
    assert!(!is_upgrade(&headers(&[("connection", "upgrade")])));
    assert!(!is_upgrade(&HeaderMap::new()));
}

#[test]
fn only_the_scheme_changes() {
    // The path and query come from routing, which under a subscription has
    // already sent this to a different host under a different prefix.
    assert_eq!(
        upstream_url("https://chatgpt.com/backend-api/codex/responses?stream=1"),
        "wss://chatgpt.com/backend-api/codex/responses?stream=1"
    );
    assert_eq!(
        upstream_url("http://127.0.0.1:9/v1/responses"),
        "ws://127.0.0.1:9/v1/responses"
    );
}

/// The handshake obeys the same credential policy as the forward path.
///
/// It used to read only the client's headers, so `forward_auth = false`
/// was ignored and the configured replacement credential never sent: the
/// same mount authenticated one way over HTTP and another over websocket.
#[test]
fn the_handshake_applies_the_upstreams_credential_policy() {
    let client = headers(&[
        ("authorization", "Bearer the-clients-key"),
        ("chatgpt-account-id", "acct"),
    ]);
    let upstream = kompressor_core::config::Upstream {
        forward_auth: false,
        headers: [(
            "Authorization".to_string(),
            "Bearer the-operators-key".to_string(),
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    };

    let carried = handshake_headers(&client, &upstream);
    let auth: Vec<_> = carried
        .iter()
        .filter(|(name, _)| name.as_str() == "authorization")
        .map(|(_, value)| value.to_str().unwrap().to_string())
        .collect();
    assert_eq!(
        auth,
        vec!["Bearer the-operators-key".to_string()],
        "exactly the configured credential, and not alongside the client's"
    );
    // Everything that is not a credential still travels.
    assert!(
        carried
            .iter()
            .any(|(name, _)| name.as_str() == "chatgpt-account-id")
    );
}

/// And with no replacement configured, `forward_auth = false` strips.
#[test]
fn the_handshake_strips_the_credential_when_told_to() {
    let carried = handshake_headers(
        &headers(&[("authorization", "Bearer the-clients-key")]),
        &kompressor_core::config::Upstream {
            forward_auth: false,
            ..Default::default()
        },
    );
    assert!(
        !carried
            .iter()
            .any(|(name, _)| name.as_str() == "authorization"),
        "forward_auth = false must strip it here as it does over HTTP"
    );
}

#[test]
fn the_credential_travels_and_the_handshake_does_not() {
    let carried = handshake_headers(
        &headers(&[
            ("authorization", "Bearer token"),
            ("chatgpt-account-id", "acct"),
            ("host", "127.0.0.1:8817"),
            ("connection", "Upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ]),
        &kompressor_core::config::Upstream {
            forward_auth: true,
            ..Default::default()
        },
    );
    let names: Vec<String> = carried.iter().map(|(n, _)| n.to_string()).collect();

    // Without this the upstream refuses the handshake outright.
    assert!(names.contains(&"authorization".to_string()));
    assert!(names.contains(&"chatgpt-account-id".to_string()));
    // These describe our listener, not the upstream, and tungstenite
    // generates its own key.
    for owned in ["host", "connection", "upgrade", "sec-websocket-key"] {
        assert!(
            !names.contains(&owned.to_string()),
            "{owned} belongs to the handshake and must not be forwarded"
        );
    }
}
