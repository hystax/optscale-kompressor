//! Which upstream a request goes to, and under whose settings.

use crate::support::{Harness, answered, answering, chat_body, log_payload};
use kompressor_proxy::failopen::Stage;
use serde_json::{Value, json};
use std::time::Duration;
use wiremock::matchers::any;
use wiremock::{Mock, ResponseTemplate};

#[tokio::test]
async fn an_upstream_using_the_default_family_detects_known_endpoints() {
    let harness = Harness::with(|config| {
        config.proxy.upstreams[0].api_family =
            kompressor_core::config::Upstream::default().api_family;
    })
    .await;
    answering(&harness).await;
    let input = log_payload(400);
    harness
        .post("/v1/chat/completions", &chat_body(&input))
        .await;
    let sent = &harness.upstream_json().await[0];
    assert!(sent["messages"][3]["content"].as_str().unwrap().len() < input.len());
}

/// A request is among those under way while the provider is answering and
/// not after, so "nothing under way" can be trusted before a restart.
#[tokio::test]
async fn a_request_is_counted_under_way_only_while_it_is() {
    let harness = Harness::new().await;
    Mock::given(any())
        .respond_with(answered().set_delay(Duration::from_millis(600)))
        .mount(&harness.server)
        .await;
    assert_eq!(harness.state.under_way().requests, 0);
    let body = chat_body(&log_payload(400));
    let sending = harness.post("/v1/chat/completions", &body);
    let watching = async {
        tokio::time::sleep(Duration::from_millis(250)).await;
        harness.state.under_way()
    };
    let (_, during) = tokio::join!(sending, watching);
    assert_eq!((during.requests, during.streams), (1, 0));
    assert_eq!(harness.state.under_way().requests, 0);
}

#[tokio::test]
async fn an_ordinary_request_is_untouched_by_the_websocket_relay() {
    // The relay ships on, and "on" has to mean *as well as*, not instead.
    //
    // It gates exactly one branch, behind `websocket::is_upgrade`, which needs
    // both `Connection: upgrade` and `Upgrade: websocket`. An ordinary POST
    // carries neither and never reaches it. That is worth a test rather than a
    // comment because the failure would be total and quiet — every HTTP
    // request relayed or refused by a proxy whose health checks all stay green
    // — and because the two transports are meant to run side by side: a codex
    // on a subscription socket and an API-key client on HTTP, through one
    // listener, at the same time.
    assert!(
        kompressor_core::config::Config::default()
            .proxy
            .websocket_relay,
        "this asserts the relay does not disturb the HTTP path, which is only \
         worth asserting while it defaults on"
    );

    let harness = Harness::new().await;
    answering(&harness).await;

    let input = log_payload(400);
    let reply = harness
        .post("/v1/chat/completions", &chat_body(&input))
        .await;

    assert_eq!(reply.status, 200);
    let sent = &harness.upstream_json().await[0];
    assert!(
        sent["messages"][3]["content"].as_str().unwrap().len() < input.len(),
        "with the relay on, a plain request must still be routed and compressed"
    );
}

/// A configuration with no `proxy.providers` table — every one written before
/// it existed — treats Anthropic and OpenAI traffic alike: the deployment's
/// mode and its `compress` switch reach both families.
#[tokio::test]
async fn an_old_configuration_treats_both_families_alike() {
    let anthropic = |input: &str| {
        json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 1024,
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_0", "content": input}
            ]}]
        })
    };
    let input = log_payload(400);

    let aggressive = Harness::with(|config| {
        config.engine.mode = kompressor_engine::Mode::Aggressive;
    })
    .await;
    answering(&aggressive).await;
    let chat = aggressive
        .post("/v1/chat/completions", &chat_body(&input))
        .await;
    let messages = aggressive.post("/v1/messages", &anthropic(&input)).await;
    assert_eq!(chat.header("x-kompressor-mode"), "aggressive");
    assert_eq!(messages.header("x-kompressor-mode"), "aggressive");

    let off = Harness::with(|config| config.proxy.compress = false).await;
    answering(&off).await;
    let chat = off.post("/v1/chat/completions", &chat_body(&input)).await;
    let messages = off.post("/v1/messages", &anthropic(&input)).await;
    assert_eq!(chat.header("x-kompressor-mode"), "off");
    assert_eq!(messages.header("x-kompressor-mode"), "off");
    let sent = off.upstream_json().await;
    assert_eq!(sent[0]["messages"][3]["content"], input);
    assert_eq!(sent[1]["messages"][0]["content"][0]["content"], input);
}

/// A provider table inherits every setting it does not name: here only
/// OpenAI's `compress` is scoped, and Anthropic still gets the deployment's
/// one-hour TTL and compression.
#[tokio::test]
async fn a_provider_table_inherits_the_settings_it_does_not_name() {
    let harness = Harness::with(|config| {
        config.proxy.cache_ttl = kompressor_core::config::CacheTtl::OneHour;
        config.proxy.providers.insert(
            "openai".into(),
            kompressor_core::config::ProviderOverrides {
                compress: Some(false),
                ..Default::default()
            },
        );
    })
    .await;
    answering(&harness).await;
    let input = log_payload(400);
    let body = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 1024,
        "system": [{"type": "text", "text": "rules", "cache_control": {"type": "ephemeral"}}],
        "messages": [{"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_0", "content": input}
        ]}]
    });
    let reply = harness.post("/v1/messages", &body).await;
    assert_ne!(reply.header("x-kompressor-mode"), "off");
    let sent = &harness.upstream_json().await[0];
    assert_eq!(
        sent["system"][0]["cache_control"]["ttl"], "1h",
        "the global TTL"
    );
    assert!(
        sent["messages"][0]["content"][0]["content"]
            .as_str()
            .unwrap()
            .len()
            < input.len(),
        "and global compression"
    );
    let reply = harness
        .post("/v1/chat/completions", &chat_body(&input))
        .await;
    assert_eq!(
        reply.header("x-kompressor-mode"),
        "off",
        "while openai's own switch holds"
    );
}

/// `proxy.providers` applies to its provider's traffic and to nothing else:
/// here Anthropic asks for one-hour entries and OpenAI is not compressed, from
/// one proxy serving both.
#[tokio::test]
async fn provider_settings_apply_to_that_provider_only() {
    let harness = Harness::with(|config| {
        use kompressor_core::config::{CacheTtl, ProviderOverrides};
        config.proxy.providers.insert(
            "anthropic".into(),
            ProviderOverrides {
                cache_ttl: Some(CacheTtl::OneHour),
                ..Default::default()
            },
        );
        config.proxy.providers.insert(
            "openai".into(),
            ProviderOverrides {
                compress: Some(false),
                ..Default::default()
            },
        );
    })
    .await;
    answering(&harness).await;

    let input = log_payload(400);
    let reply = harness
        .post("/v1/chat/completions", &chat_body(&input))
        .await;
    assert_eq!(
        reply.header("x-kompressor-mode"),
        "off",
        "openai is not compressed"
    );
    let sent = &harness.upstream_json().await[0];
    assert_eq!(
        sent["messages"][3]["content"], input,
        "and goes out as it came"
    );

    let body = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 1024,
        "system": [{"type": "text", "text": "rules", "cache_control": {"type": "ephemeral"}}],
        "messages": [
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_0", "content": input}
            ]}
        ]
    });
    let reply = harness.post("/v1/messages", &body).await;
    assert_ne!(
        reply.header("x-kompressor-mode"),
        "off",
        "anthropic still compresses"
    );
    let sent = &harness.upstream_json().await[1];
    assert_eq!(
        sent["system"][0]["cache_control"]["ttl"], "1h",
        "and asks for an hour"
    );
    assert!(
        sent["messages"][0]["content"][0]["content"]
            .as_str()
            .unwrap()
            .len()
            < input.len()
    );
}

#[tokio::test]
async fn a_path_no_upstream_claims_is_a_404_rather_than_a_guess() {
    let harness = Harness::with(|config| {
        config.proxy.upstreams[0].path_prefix = "/openai".to_string();
    })
    .await;
    answering(&harness).await;

    let reply = harness
        .post("/somewhere/else", &json!({"hello": "world"}))
        .await;
    assert_eq!(reply.status, 404);
    assert!(harness.upstream_bodies().await.is_empty());
}

/// The mount is chosen on the path as sent; the upstream URL is built by a
/// parser that resolves `..`. A path that climbed out of its mount went to the
/// upstream under that mount's settings and credential.
#[tokio::test]
async fn a_path_cannot_climb_out_of_the_mount_that_claimed_it() {
    let harness = Harness::with(|config| {
        config.proxy.upstreams[0].path_prefix = "/openai".to_string();
    })
    .await;
    answering(&harness).await;

    for path in [
        "/openai/../v1/organizations",
        "/openai/%2e%2e/v1/organizations",
        "/openai/v1/./chat/completions",
    ] {
        let reply = harness.post(path, &json!({"hello": "world"})).await;
        assert_eq!(reply.status, 400, "{path}");
    }
    assert!(
        harness.upstream_bodies().await.is_empty(),
        "nothing reached the upstream"
    );
}

#[tokio::test]
async fn a_non_completion_endpoint_is_relayed_without_being_parsed() {
    let harness = Harness::new().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(&harness.server)
        .await;

    let body = json!({"input": log_payload(400), "model": "text-embedding-3-large"});
    let reply = harness.post("/v1/embeddings", &body).await;

    assert_eq!(reply.status, 200);
    assert_eq!(harness.upstream_bodies().await[0], body.to_string());
}

/// An endpoint that is not a completion is piped, not read whole: there is
/// nothing in it to intercept. Read whole, a reply past `max_body_bytes` was a
/// 502 and a streamed one reached the caller only when it had ended.
#[tokio::test]
async fn a_reply_from_an_endpoint_that_is_not_walked_is_not_held_to_the_body_limit() {
    let harness = Harness::with(|config| {
        config.proxy.max_body_bytes = 4096;
    })
    .await;
    let lines: String = (0..400)
        .map(|i| format!("{{\"response\":\"token {i}\",\"done\":false}}\n"))
        .collect();
    assert!(lines.len() > 4096 * 2);
    for (status, kind) in [(200, "application/x-ndjson"), (404, "application/json")] {
        harness.server.reset().await;
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(status).set_body_raw(lines.clone().into_bytes(), kind),
            )
            .mount(&harness.server)
            .await;
        let reply = harness
            .post("/api/generate", &json!({"model": "m", "prompt": "hi"}))
            .await;
        assert_eq!(reply.status, status, "{kind}");
        assert_eq!(reply.body.len(), lines.len(), "the whole reply, as sent");
    }
}

#[tokio::test]
async fn a_mount_prefix_is_stripped_before_the_endpoint_is_recognised() {
    let harness = Harness::with(|config| {
        config.proxy.upstreams[0].path_prefix = "/openai".to_string();
        config.proxy.upstreams[0].strip_prefix = true;
    })
    .await;
    answering(&harness).await;

    harness
        .post("/openai/v1/chat/completions", &chat_body(&log_payload(400)))
        .await;

    let received = harness.server.received_requests().await.unwrap();
    assert_eq!(received[0].url.path(), "/v1/chat/completions");
    let upstream: Value = serde_json::from_slice(&received[0].body).unwrap();
    assert!(
        upstream["messages"][3]["content"]
            .as_str()
            .unwrap()
            .contains("ref:k_"),
        "the family is recognised from the path the provider sees, not ours"
    );
}

#[tokio::test]
async fn a_tenants_configured_mode_applies_when_the_request_names_none() {
    use kompressor_core::config::{ApiKey, AuthConfig, AuthMode};

    let harness = Harness::with(|config| {
        config.auth = AuthConfig {
            mode: AuthMode::ApiKeys,
            keys: vec![ApiKey {
                key: "sk-team-a".into(),
                tenant: "team-a".into(),
                enabled: true,
                mode: Some(kompressor_engine::Mode::Aggressive),
            }],
            secret: String::new(),
        };
    })
    .await;
    answering(&harness).await;

    let reply = harness
        .post_with(
            "/v1/chat/completions",
            &chat_body(&log_payload(400)),
            &[("x-kompressor-key", "sk-team-a")],
        )
        .await;

    assert_eq!(reply.header("x-kompressor-mode"), "aggressive");
    let upstream = &harness.upstream_json().await[0];
    assert!(
        !upstream["messages"][3]["content"]
            .as_str()
            .unwrap()
            .contains("ref:k_"),
        "aggressive elides without retaining, so there is no handle to offer"
    );
    assert!(upstream.get("tools").is_none());
}

#[tokio::test]
async fn a_lowercase_bearer_scheme_resolves_the_same_tenant_as_the_canonical_one() {
    use kompressor_core::config::{ApiKey, AuthConfig, AuthMode};

    let harness = Harness::with(|config| {
        config.auth = AuthConfig {
            mode: AuthMode::ApiKeys,
            keys: vec![ApiKey {
                key: "sk-team-a".into(),
                tenant: "team-a".into(),
                enabled: true,
                mode: Some(kompressor_engine::Mode::Aggressive),
            }],
            secret: String::new(),
        };
    })
    .await;
    answering(&harness).await;

    let reply = harness
        .post_with(
            "/v1/chat/completions",
            &chat_body(&log_payload(400)),
            &[("authorization", "bearer sk-team-a")],
        )
        .await;

    assert_eq!(
        reply.header("x-kompressor-mode"),
        "aggressive",
        "a lowercase bearer key must resolve its tenant"
    );
    assert_eq!(harness.failopen.count(Stage::Auth), 0);
}

#[tokio::test]
async fn a_lowercase_bearer_scheme_split_by_a_tab_resolves_the_tenant() {
    use kompressor_core::config::{ApiKey, AuthConfig, AuthMode};

    let harness = Harness::with(|config| {
        config.auth = AuthConfig {
            mode: AuthMode::ApiKeys,
            keys: vec![ApiKey {
                key: "sk-team-a".into(),
                tenant: "team-a".into(),
                enabled: true,
                mode: Some(kompressor_engine::Mode::Aggressive),
            }],
            secret: String::new(),
        };
    })
    .await;
    answering(&harness).await;

    let reply = harness
        .post_with(
            "/v1/chat/completions",
            &chat_body(&log_payload(400)),
            &[("authorization", "bearer\tsk-team-a")],
        )
        .await;

    assert_eq!(
        reply.header("x-kompressor-mode"),
        "aggressive",
        "a lowercase bearer key must resolve its tenant"
    );
    assert_eq!(harness.failopen.count(Stage::Auth), 0);
}

#[tokio::test]
async fn an_authorization_value_without_a_bearer_key_resolves_no_tenant() {
    use kompressor_core::config::{ApiKey, AuthConfig, AuthMode};

    let harness = Harness::with(|config| {
        config.auth = AuthConfig {
            mode: AuthMode::ApiKeys,
            keys: vec![ApiKey {
                key: "sk-team-a".into(),
                tenant: "team-a".into(),
                enabled: true,
                mode: Some(kompressor_engine::Mode::Aggressive),
            }],
            secret: String::new(),
        };
    })
    .await;
    answering(&harness).await;

    // a bare key, another scheme, and a truncated `bearer` are not Bearer
    // credentials; none may resolve the tenant
    let values = ["sk-team-a", "Basic sk-team-a", "bearer", "bearer   "];
    for value in values {
        let reply = harness
            .post_with(
                "/v1/chat/completions",
                &chat_body(&log_payload(400)),
                &[("authorization", value)],
            )
            .await;
        assert_ne!(
            reply.header("x-kompressor-mode"),
            "aggressive",
            "{value:?} must not resolve the team-a tenant"
        );
    }
    assert_eq!(harness.failopen.count(Stage::Auth), values.len() as u64);
}

#[tokio::test]
async fn a_credential_the_proxy_cannot_resolve_costs_attribution_and_not_the_request() {
    use kompressor_core::config::{AuthConfig, AuthMode};

    let harness = Harness::with(|config| {
        config.auth = AuthConfig {
            mode: AuthMode::ApiKeys,
            keys: Vec::new(),
            secret: String::new(),
        };
    })
    .await;
    answering(&harness).await;

    // the client is presenting its *provider* key, which is none of our
    // business; answering 401 here would break a call the provider would have
    // answered
    let reply = harness
        .post_with(
            "/v1/chat/completions",
            &chat_body(&log_payload(400)),
            &[("authorization", "Bearer sk-openai-live")],
        )
        .await;

    assert_eq!(reply.status, 200);
    assert_eq!(harness.failopen.count(Stage::Auth), 1);
    assert_eq!(
        harness.upstream_headers().await["authorization"],
        "Bearer sk-openai-live"
    );
}
