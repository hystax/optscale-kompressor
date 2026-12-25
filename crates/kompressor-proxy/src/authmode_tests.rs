use super::*;
use http::HeaderValue;

fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in pairs {
        out.insert(*name, HeaderValue::from_str(value).unwrap());
    }
    out
}

#[test]
fn a_subscription_cli_is_recognised_by_its_agent_not_its_token() {
    // The literal shape Claude Code 2.1.278 sends: an OAuth token carried
    // by a subscription client. Reading the token alone calls this OAuth,
    // which is the classification that loses the distinction.
    let claude = headers(&[
        (
            "user-agent",
            "claude-cli/2.1.278 (external, claude-desktop)",
        ),
        ("authorization", "Bearer sk-ant-oat01-EXAMPLE"),
    ]);
    assert_eq!(classify(&claude), AuthMode::Subscription);

    let codex = headers(&[("user-agent", "codex_exec/0.155.1 (Linux Mint)")]);
    assert_eq!(classify(&codex), AuthMode::Subscription);
}

/// The same binaries run against a plain API key. There the caller pays per
/// token, there is no subscription to protect, and dropping our correlation
/// id would cost debuggability for nothing.
#[test]
fn a_known_cli_holding_an_api_key_is_still_pay_as_you_go() {
    let codex_key = headers(&[
        ("user-agent", "codex_exec/0.155.1 (Linux Mint)"),
        ("authorization", "Bearer sk-proj-EXAMPLE"),
    ]);
    assert_eq!(classify(&codex_key), AuthMode::Payg);

    let claude_key = headers(&[
        ("user-agent", "claude-cli/2.1.278"),
        ("x-api-key", "sk-ant-api03-EXAMPLE"),
    ]);
    assert_eq!(classify(&claude_key), AuthMode::Payg);
}

/// The interactive codex on a ChatGPT plan, as its agent strings read in
/// 0.162 and 0.164. Neither was listed, so without the account header
/// these were OAuth, and went to api.openai.com.
#[test]
fn the_interactive_codex_on_a_chatgpt_plan_is_a_subscription() {
    for agent in [
        "codex_cli_rs/0.162.1 (Windows 10.0.26200; x86_64) WindowsTerminal",
        "codex-tui/0.164.0 (Windows 10.0.26200; x86_64) unknown (codex-tui; 0.164.0)",
    ] {
        let codex = headers(&[("user-agent", agent), ("authorization", "Bearer a.b.c")]);
        assert_eq!(classify(&codex), AuthMode::Subscription, "{agent}");
    }
}

/// The account header settles it whatever the agent string says, so a
/// Codex front end not listed by name still reaches chatgpt.com. Codex
/// 0.164 sends it with the plan's token; an API key in its place is not a
/// subscription, account or not.
#[test]
fn a_chatgpt_account_marks_a_subscription_unless_a_key_is_sent() {
    let unlisted = headers(&[
        ("user-agent", "Codex Desktop/26.1021.31345"),
        ("authorization", "Bearer a.b.c"),
        ("chatgpt-account-id", "EXAMPLE"),
    ]);
    assert_eq!(classify(&unlisted), AuthMode::Subscription);

    let keyed = headers(&[
        ("authorization", "Bearer sk-proj-EXAMPLE"),
        ("chatgpt-account-id", "EXAMPLE"),
    ]);
    assert_eq!(classify(&keyed), AuthMode::Payg);
}

/// The agent strings this branch added reach every platform, not only
/// Windows. Under an API key -- the harbor codex runs, and any CI use --
/// they must stay pay-as-you-go, or the request is routed to chatgpt.com
/// and the key refused there.
#[test]
fn a_newly_listed_codex_front_end_on_an_api_key_stays_payg() {
    for agent in [
        "codex_cli_rs/0.162.1 (Ubuntu 24.4.0; x86_64) xterm-256color",
        "codex-tui/0.164.0 (Mac OS 15.1.0; arm64) iTerm.app",
        "codex_vscode/0.164.0",
        "codex_exec/0.164.0 (Ubuntu 24.4.0; x86_64) dumb",
    ] {
        let keyed = headers(&[
            ("user-agent", agent),
            ("authorization", "Bearer sk-proj-EXAMPLE"),
        ]);
        assert_eq!(classify(&keyed), AuthMode::Payg, "{agent}");
    }
}

#[test]
fn a_nested_agent_string_still_matches() {
    let nested = headers(&[("user-agent", "some-host/1.0 claude-cli/2.1.278")]);
    assert_eq!(classify(&nested), AuthMode::Subscription);
}

#[test]
fn api_keys_are_pay_as_you_go() {
    assert_eq!(
        classify(&headers(&[(
            "authorization",
            "Bearer sk-ant-api03-EXAMPLE"
        )])),
        AuthMode::Payg
    );
    assert_eq!(
        classify(&headers(&[("authorization", "Bearer sk-proj-EXAMPLE")])),
        AuthMode::Payg
    );
    assert_eq!(
        classify(&headers(&[("x-api-key", "EXAMPLE")])),
        AuthMode::Payg
    );
}

#[test]
fn oauth_without_a_known_agent_is_its_own_class() {
    assert_eq!(
        classify(&headers(&[(
            "authorization",
            "Bearer sk-ant-oat01-EXAMPLE"
        )])),
        AuthMode::OAuth
    );
    assert_eq!(
        classify(&headers(&[("authorization", "Bearer a.b.c")])),
        AuthMode::OAuth,
        "a JWT is not an API key"
    );
    assert_eq!(
        classify(&headers(&[(
            "authorization",
            "AWS4-HMAC-SHA256 Credential=EXAMPLE"
        )])),
        AuthMode::OAuth,
        "a signed cloud credential is not a per-token key"
    );
}

#[test]
fn an_unidentifiable_caller_gets_the_permissive_default() {
    // Nothing is disabled by Payg, so the ambiguous case costs nothing.
    assert_eq!(classify(&HeaderMap::new()), AuthMode::Payg);
    let odd = headers(&[("user-agent", "curl/8.5.0")]);
    assert_eq!(classify(&odd), AuthMode::Payg);
}

#[test]
fn a_non_utf8_agent_does_not_panic_or_misclassify() {
    let mut map = HeaderMap::new();
    map.insert(
        http::header::USER_AGENT,
        HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap(),
    );
    map.insert("x-api-key", HeaderValue::from_static("EXAMPLE"));
    assert_eq!(classify(&map), AuthMode::Payg);
}
