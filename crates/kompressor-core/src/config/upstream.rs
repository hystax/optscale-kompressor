//! `[[proxy.upstreams]]`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Upstream {
    pub name: String,
    pub path_prefix: String,
    pub strip_prefix: bool,
    pub base_url: String,
    /// `auto` (default), `openai`, `anthropic`, or `passthrough`.
    ///
    /// Except for `passthrough`, this does not change routing. The wire family is derived
    /// from the path the upstream will see, by `kompressor_wire::detect_family`,
    /// which already resolves it through a mount prefix — `/openai/v1/messages`
    /// is recognised as Anthropic Messages whatever this field says. It is kept
    /// because a config file is also documentation, and a mount whose family is
    /// written down is easier to read than one where it must be inferred from a
    /// path. Making it an override is tracked in the README's feature list.
    pub api_family: String,
    /// Forward the client's own credentials rather than substituting ours.
    pub forward_auth: bool,
    pub headers: BTreeMap<String, String>,
    /// Where this mount's traffic goes when the caller pays by subscription.
    ///
    /// Routing is otherwise decided by path alone, which is the rule a client
    /// can reason about from the outside. Subscription traffic breaks that
    /// rule at the provider, not here: Codex sends the same Responses body to
    /// `api.openai.com/v1/responses` under an API key and to
    /// `chatgpt.com/backend-api/codex/responses` under a ChatGPT plan, and the
    /// only thing distinguishing them is the credential. A proxy that forwards
    /// by path alone therefore sends half its callers somewhere that 404s —
    /// and Codex reads a 404 on that surface as an invalid session and stops
    /// using the subscription at all.
    ///
    /// `None` keeps the path-only rule, so a mount that does not set this
    /// behaves exactly as it did before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription: Option<SubscriptionUpstream>,
}

/// The base URL and prefix an upstream uses for subscription callers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SubscriptionUpstream {
    /// The host subscription traffic belongs to, e.g. `https://chatgpt.com`.
    pub base_url: String,
    /// What the mount's `path_prefix` becomes upstream. `/v1/responses` under a
    /// mount prefixed `/v1` with `rewrite_prefix = "/backend-api/codex"`
    /// becomes `/backend-api/codex/responses`.
    ///
    /// Empty leaves the path alone, which is right for a provider that changes
    /// only the host.
    pub rewrite_prefix: String,
}

impl Default for Upstream {
    fn default() -> Self {
        Upstream {
            name: String::new(),
            path_prefix: String::new(),
            strip_prefix: false,
            base_url: String::new(),
            api_family: "auto".to_string(),
            forward_auth: true,
            headers: BTreeMap::new(),
            subscription: None,
        }
    }
}
