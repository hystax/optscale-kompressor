//! How the client in front of us pays, and what that permits us to change.
//!
//! The proxy has one header policy today and applies it to every caller. That
//! is wrong for one class of client and measurably so: a subscription CLI is
//! rate-limited by request count against a provider that fingerprints its own
//! agent, so every header we add or rewrite is drift the provider can see and
//! the caller did not ask for. An API key holder has no such exposure — they
//! pay per token and nothing about the request identifies a product.
//!
//! Measured against Claude Code 2.1.278, which sends:
//!
//! ```text
//! user-agent: claude-cli/2.1.278 (external, claude-desktop, agent-sdk/…)
//! accept-encoding: gzip, deflate, br, zstd
//! authorization: Bearer sk-ant-oat01-…
//! ```
//!
//! and to which the proxy currently adds an `x-request-id` the real client
//! never sends.
//!
//! The classification is advisory: it decides what we *refrain* from doing, it
//! never enables a transform. A misread here costs at most a lost correlation
//! id, which is why the default on anything ambiguous is the permissive one.

use http::HeaderMap;

/// How the caller in front of the proxy pays for tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AuthMode {
    /// A per-token API key. Nothing about the request identifies a product, so
    /// the proxy's ordinary header policy applies.
    Payg,
    /// An OAuth bearer or cloud-IAM credential that is not a known CLI. Treated
    /// as pay-as-you-go for header purposes; broken out because the two are
    /// different facts and a future policy may want to tell them apart.
    OAuth,
    /// A subscription-bound CLI or IDE. The provider bills by request and
    /// recognises its own client, so the request is relayed as close to
    /// byte-identical as the proxy can manage.
    Subscription,
}

impl AuthMode {
    /// Stable label for logs and stats rows.
    pub fn as_str(self) -> &'static str {
        match self {
            AuthMode::Payg => "payg",
            AuthMode::OAuth => "oauth",
            AuthMode::Subscription => "subscription",
        }
    }

    /// Whether the proxy must avoid adding headers of its own to the upstream
    /// request.
    pub fn is_subscription(self) -> bool {
        self == AuthMode::Subscription
    }
}

/// User-Agent fragments that identify a subscription-bound CLI.
///
/// Matched as a substring of the lowercased value rather than a prefix: some of
/// these embed a parent agent's UA ahead of their own, and a prefix test would
/// miss exactly the nested case that matters.
const SUBSCRIPTION_AGENTS: &[&str] = &[
    "claude-cli/",
    "claude-code/",
    "codex-cli/",
    // The interactive codex (`codex_cli_rs` until 0.162, `codex-tui` from
    // 0.164), and the one inside the VS Code extension.
    "codex_cli_rs/",
    "codex-tui/",
    "codex_vscode/",
    "codex_exec/",
    "cursor/",
    "claude-vscode/",
    "github-copilot/",
    "anthropic-cli/",
];

/// Classify a request by its headers.
///
/// Both signals are needed and neither alone is enough.
///
/// The token shape alone gets Claude Code backwards: it carries an
/// `sk-ant-oat…` OAuth token and is a subscription client, not a generic OAuth
/// caller. The User-Agent alone gets the other half backwards: the same
/// binaries run against a plain API key, and there the caller pays per token,
/// no subscription is at stake, and suppressing our correlation id costs
/// debuggability for nothing. So a request is `Subscription` only when a known
/// CLI is carrying something that is *not* a per-token key.
pub fn classify(headers: &HeaderMap) -> AuthMode {
    let agent = headers
        .get(http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let known_cli = SUBSCRIPTION_AGENTS
        .iter()
        .any(|needle| agent.contains(needle));
    // Codex on a ChatGPT plan names the account the request bills to, from
    // whichever of its front ends it runs — including those whose agent string
    // is not listed above. Nothing paying per token sends it.
    let chatgpt_account = headers.contains_key("chatgpt-account-id");
    if (known_cli || chatgpt_account) && !carries_api_key(headers) {
        return AuthMode::Subscription;
    }

    let bearer = headers
        .get(http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if let Some(value) = bearer {
        let token = value.strip_prefix("Bearer ").map(str::trim);
        match token {
            // `sk-ant-oat…` is Anthropic's OAuth token and shares the `sk-`
            // prefix with the API keys below, so it has to be tested first.
            Some(token) if token.starts_with("sk-ant-oat") => return AuthMode::OAuth,
            Some(token) if token.starts_with("sk-") => return AuthMode::Payg,
            // three dot-separated segments is a JWT, which no provider issues
            // as a per-token API key
            Some(token) if token.split('.').count() == 3 => return AuthMode::OAuth,
            Some(_) => return AuthMode::Payg,
            // a non-Bearer scheme is a signed cloud credential (SigV4 and
            // friends); never a per-token key
            None => return AuthMode::OAuth,
        }
    }

    if carries_api_key(headers) {
        return AuthMode::Payg;
    }
    AuthMode::Payg
}

/// Whether the caller presented a per-token API key rather than a subscription
/// or cloud credential.
///
/// `sk-ant-oat…` is excluded deliberately: it shares the `sk-` prefix with the
/// API keys but is Anthropic's OAuth token, which is exactly the subscription
/// case this has to keep.
fn carries_api_key(headers: &HeaderMap) -> bool {
    if headers.contains_key("x-api-key") || headers.contains_key("x-goog-api-key") {
        return true;
    }
    headers
        .get(http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .is_some_and(|token| token.starts_with("sk-") && !token.starts_with("sk-ant-oat"))
}

#[cfg(test)]
#[path = "authmode_tests.rs"]
mod tests;
