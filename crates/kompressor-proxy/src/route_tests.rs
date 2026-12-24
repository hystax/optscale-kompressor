use super::*;

fn upstream(name: &str, prefix: &str, strip: bool) -> Upstream {
    Upstream {
        name: name.to_string(),
        path_prefix: prefix.to_string(),
        strip_prefix: strip,
        base_url: format!("https://{name}.example"),
        ..Default::default()
    }
}

fn config(upstreams: Vec<Upstream>, default: &str) -> ProxyConfig {
    ProxyConfig {
        upstreams,
        default_upstream: default.to_string(),
        ..Default::default()
    }
}

#[test]
fn the_first_matching_prefix_wins() {
    let config = config(
        vec![
            upstream("anthropic", "/v1/messages", false),
            upstream("openai", "", false),
        ],
        "",
    );
    assert_eq!(
        match_upstream(&config, "/v1/messages").map(|u| u.name.as_str()),
        Some("anthropic")
    );
    assert_eq!(
        match_upstream(&config, "/v1/chat/completions").map(|u| u.name.as_str()),
        Some("openai"),
        "an empty prefix is the catch-all"
    );
}

#[test]
fn a_catch_all_cannot_shadow_a_specific_mount() {
    let config = config(
        vec![
            upstream("default", "", false),
            upstream("anthropic", "/v1/messages", false),
        ],
        "",
    );
    assert_eq!(
        match_upstream(&config, "/v1/messages").map(|u| u.name.as_str()),
        Some("anthropic")
    );
    assert_eq!(
        match_upstream(&config, "/v1/messages-extra").map(|u| u.name.as_str()),
        Some("default"),
        "a prefix must end at a path segment boundary"
    );
}

#[test]
fn a_mount_written_with_a_trailing_slash_strips_it_the_same_way() {
    let mut mount = upstream("ollama", "/ollama/", true);
    mount.base_url = "https://ollama.example".into();
    // The bare mount point maps to the upstream root, not to a path the
    // provider has never heard of.
    assert_eq!(
        route_for(&mount, "/ollama", None, false).url,
        "https://ollama.example/"
    );
    assert_eq!(
        route_for(&mount, "/ollama/v1/chat", None, false).url,
        "https://ollama.example/v1/chat"
    );
}

#[test]
fn a_trailing_slash_does_not_decide_between_two_mounts() {
    let config = config(
        vec![
            upstream("plain", "/v1", false),
            upstream("slashed", "/v1/", true),
        ],
        "",
    );
    assert_eq!(
        match_upstream(&config, "/v1/responses").map(|u| u.name.as_str()),
        Some("plain"),
        "same mount point, so the earlier one wins as it always did"
    );
}

#[test]
fn an_unmatched_path_falls_back_only_to_a_named_default() {
    let specific = config(vec![upstream("anthropic", "/v1/messages", false)], "");
    assert!(match_upstream(&specific, "/v1/chat/completions").is_none());

    let defaulted = config(
        vec![upstream("anthropic", "/v1/messages", false)],
        "anthropic",
    );
    assert_eq!(
        match_upstream(&defaulted, "/v1/chat/completions").map(|u| u.name.as_str()),
        Some("anthropic")
    );
}

#[test]
fn a_stripped_mount_prefix_leaves_an_absolute_upstream_path() {
    let ollama = upstream("ollama", "/ollama", true);
    let route = route_for(
        &ollama,
        "/ollama/v1/chat/completions",
        Some("stream=1"),
        false,
    );
    assert_eq!(route.path, "/v1/chat/completions");
    assert_eq!(
        route.url,
        "https://ollama.example/v1/chat/completions?stream=1"
    );

    // stripping the whole path must not leave a relative URL pointing at
    // the upstream's root
    let bare = route_for(&ollama, "/ollama", None, false);
    assert_eq!(bare.path, "/");
}

#[test]
fn a_mount_prefix_that_is_kept_reaches_the_upstream_as_it_arrived() {
    let openai = upstream("openai", "/v1", false);
    let route = route_for(&openai, "/v1/chat/completions", None, false);
    assert_eq!(route.path, "/v1/chat/completions");
    assert_eq!(route.url, "https://openai.example/v1/chat/completions");
}

/// The mount a `kompressor wrap codex` session installs.
fn codex_mount() -> Upstream {
    Upstream {
        name: "openai".into(),
        path_prefix: "/v1".into(),
        base_url: "https://api.openai.com".into(),
        api_family: "openai".into(),
        subscription: Some(SubscriptionUpstream {
            base_url: "https://chatgpt.com".into(),
            rewrite_prefix: "/backend-api/codex".into(),
        }),
        ..Default::default()
    }
}

#[test]
fn the_origin_is_the_host_actually_used_not_the_mount() {
    let mount = codex_mount();
    assert_eq!(
        route_for(&mount, "/v1/responses", None, true).origin(),
        "https://chatgpt.com"
    );
    assert_eq!(
        route_for(&mount, "/v1/responses", None, false).origin(),
        "https://api.openai.com"
    );
    // A query string is not part of the origin.
    assert_eq!(
        route_for(&mount, "/v1/responses", Some("stream=1"), false).origin(),
        "https://api.openai.com"
    );
}

#[test]
fn a_subscription_caller_is_routed_to_the_subscription_host_and_path() {
    let mount = codex_mount();
    let route = route_for(&mount, "/v1/responses", None, true);
    assert_eq!(route.url, "https://chatgpt.com/backend-api/codex/responses");
    // The family is read off the forwarded path, so the rewrite has to
    // leave something the compressor still recognises.
    assert_eq!(route.path, "/backend-api/codex/responses");
    assert_eq!(
        kompressor_wire::detect_family(&route.path),
        Some(kompressor_wire::ApiFamily::OpenAiResponses)
    );
}

#[test]
fn the_same_request_under_an_api_key_is_routed_to_the_ordinary_host() {
    let mount = codex_mount();
    let route = route_for(&mount, "/v1/responses", Some("x=1"), false);
    assert_eq!(route.url, "https://api.openai.com/v1/responses?x=1");
    assert_eq!(route.path, "/v1/responses");
}

#[test]
fn a_mount_without_a_subscription_override_ignores_the_flag() {
    let plain = upstream("openai", "/v1", false);
    let payg = route_for(&plain, "/v1/responses", None, false);
    let subscribed = route_for(&plain, "/v1/responses", None, true);
    assert_eq!(payg.url, subscribed.url);
}

#[test]
fn an_override_that_only_moves_the_host_leaves_the_path_alone() {
    let mut mount = codex_mount();
    mount.subscription = Some(SubscriptionUpstream {
        base_url: "https://chatgpt.com".into(),
        rewrite_prefix: String::new(),
    });
    let route = route_for(&mount, "/v1/responses", None, true);
    assert_eq!(route.url, "https://chatgpt.com/v1/responses");
}

/// The packaged macOS mounts that matter here: Codex owns `/v1`, Claude
/// owns `/v1/messages` and `/api`.
fn packaged() -> ProxyConfig {
    let mut openai = upstream("openai", "/v1", false);
    openai.base_url = "https://api.openai.com".into();
    openai.subscription = Some(SubscriptionUpstream {
        base_url: "https://chatgpt.com".into(),
        rewrite_prefix: "/backend-api/codex".into(),
    });
    let mut anthropic = upstream("anthropic", "/v1/messages", false);
    anthropic.base_url = "https://api.anthropic.com".into();
    let mut anthropic_api = upstream("anthropic-api", "/api", false);
    anthropic_api.base_url = "https://api.anthropic.com".into();
    config(vec![openai, anthropic, anthropic_api], "")
}

#[test]
fn an_intercepted_request_never_leaves_for_another_host() {
    // The reported failure: a Claude Code subscription request to
    // api.anthropic.com/v1/code/sessions, which path-only routing gave to
    // the Codex mount and so to chatgpt.com.
    let config = packaged();
    assert_eq!(
        match_upstream(&config, "/v1/code/sessions").map(|u| u.name.as_str()),
        Some("openai"),
        "path-only routing is unchanged for clients pointed at the proxy"
    );
    let matched =
        match_upstream_for_origin(&config, "api.anthropic.com", 443, "/v1/code/sessions", true);
    assert_eq!(matched.name, INTERCEPT_PASSTHROUGH);
    assert_eq!(matched.api_family, "passthrough");
    assert!(matched.forward_auth);
    let route = route_for(&matched, "/v1/code/sessions", Some("limit=1"), true);
    assert_eq!(
        route.url,
        "https://api.anthropic.com/v1/code/sessions?limit=1"
    );
}

#[test]
fn an_intercepted_request_still_takes_a_mount_on_its_own_host() {
    let config = packaged();
    for (path, name) in [
        ("/v1/messages", "anthropic"),
        ("/v1/messages/count_tokens", "anthropic"),
        ("/api/oauth/profile", "anthropic-api"),
    ] {
        let matched = match_upstream_for_origin(&config, "api.anthropic.com", 443, path, true);
        assert_eq!(matched.name, name, "{path}");
        assert!(matches!(matched, Cow::Borrowed(_)), "{path}");
    }
}

#[test]
fn the_host_a_mount_sends_to_depends_on_how_the_caller_pays() {
    // The Codex mount sends subscription callers to chatgpt.com and API
    // keys to api.openai.com, so it is chatgpt.com's mount only for the
    // former.
    let config = packaged();
    assert_eq!(
        match_upstream_for_origin(&config, "chatgpt.com", 443, "/v1/responses", true).name,
        "openai"
    );
    assert_eq!(
        match_upstream_for_origin(&config, "chatgpt.com", 443, "/v1/responses", false).name,
        INTERCEPT_PASSTHROUGH
    );
    assert_eq!(
        match_upstream_for_origin(&config, "api.openai.com", 443, "/v1/responses", false).name,
        "openai"
    );
}

#[test]
fn hosts_compare_without_case_and_ports_must_agree() {
    let config = packaged();
    assert_eq!(
        match_upstream_for_origin(&config, "API.Anthropic.com", 443, "/v1/messages", false).name,
        "anthropic"
    );
    let other_port =
        match_upstream_for_origin(&config, "api.anthropic.com", 8443, "/v1/messages", false);
    assert_eq!(other_port.name, INTERCEPT_PASSTHROUGH);
    assert_eq!(
        route_for(&other_port, "/v1/messages", None, false).url,
        "https://api.anthropic.com:8443/v1/messages"
    );
}

#[test]
fn the_default_upstream_does_not_catch_an_intercepted_request() {
    let mut config = packaged();
    config.default_upstream = "openai".into();
    assert_eq!(
        match_upstream_for_origin(&config, "api.anthropic.com", 443, "/v1/models", false).name,
        INTERCEPT_PASSTHROUGH
    );
}

#[test]
fn an_ipv6_origin_gets_its_brackets_back() {
    let config = packaged();
    let matched = match_upstream_for_origin(&config, "2001:db8::1", 443, "/x", false);
    assert_eq!(matched.base_url, "https://[2001:db8::1]");
}

#[test]
fn dot_segments_are_seen_as_the_url_parser_sees_them() {
    for path in [
        "/v1/messages/../files",
        "/v1/messages/..",
        "/v1/messages/%2e%2e/files",
        "/v1/messages/%2E%2e/files",
        "/v1/messages/.%2e/files",
        "/v1/messages/./x",
        "/v1/messages/%2e/x",
        "/v1/messages\\..\\files",
        "/..",
    ] {
        assert!(has_dot_segment(path), "{path}");
        // And it is the parser's reading that matters: each of these leaves
        // the mount once the upstream URL is built from it.
        let built = reqwest::Url::parse(&format!("https://upstream.example{path}")).unwrap();
        assert!(
            !built.path().starts_with("/v1/messages/") || built.path() == "/v1/messages/x",
            "{path} -> {}",
            built.path()
        );
    }
    for path in [
        "/v1/messages",
        "/v1/files/report.v2.json",
        "/v1/models/gpt-4.1",
        "/v1/...",
        "/v1/.well-known/x",
        "/v1/a..b",
        "/v1/%2e%2e%2e",
        "/",
        "",
    ] {
        assert!(!has_dot_segment(path), "{path}");
    }
}
