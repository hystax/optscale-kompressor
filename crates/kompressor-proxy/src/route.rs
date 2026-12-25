//! Which upstream a path belongs to, and what URL the request is forwarded to.
//!
//! Routing is by the longest matching path prefix. A catch-all mount therefore
//! cannot hide a more specific provider just because it appears first.

use std::borrow::Cow;

use kompressor_core::config::{ProxyConfig, SubscriptionUpstream, Upstream};

/// The upstream a request was routed to and the URL it will be sent to.
#[derive(Clone, Debug)]
pub struct Route<'a> {
    /// The matched upstream.
    pub upstream: &'a Upstream,
    /// The absolute upstream URL, query string included.
    pub url: String,
    /// The path as the upstream will see it, which is what decides the API
    /// family: a mount prefix is ours, not the provider's.
    pub path: String,
}

impl Route<'_> {
    /// The origin the request is actually sent to, for the record this run
    /// leaves behind.
    ///
    /// Not `upstream.base_url`: that is the mount as configured, and under a
    /// subscription the same mount sends to a different host. Recording the
    /// configured value made every row of a live ChatGPT-plan session read
    /// `https://api.openai.com` for traffic that went to `chatgpt.com`.
    pub fn origin(&self) -> &str {
        let after_scheme = match self.url.find("://") {
            Some(at) => at + 3,
            None => 0,
        };
        match self.url[after_scheme..].find('/') {
            Some(slash) => &self.url[..after_scheme + slash],
            None => &self.url,
        }
    }
}

/// Find the upstream for a path.
///
/// An empty `path_prefix` matches everything, which is how a single-provider
/// deployment is configured. `default_upstream` is consulted only when no
/// prefix matched, so a catch-all cannot shadow a specific mount.
pub fn match_upstream<'a>(config: &'a ProxyConfig, path: &str) -> Option<&'a Upstream> {
    if let Some(upstream) = longest_prefix(config.upstreams.iter(), path) {
        return Some(upstream);
    }
    if config.default_upstream.is_empty() {
        return None;
    }
    config
        .upstreams
        .iter()
        .find(|upstream| upstream.name == config.default_upstream)
}

/// Find the upstream for a request the intercept listener decrypted for
/// `host:port`.
///
/// Path-only routing is right for a client that was pointed at the proxy: the
/// mount *is* the destination. It is wrong for an intercepted one, which
/// already named its destination in the `CONNECT` and the SNI. With Codex's
/// `/v1` mount configured, Claude Code's `api.anthropic.com/v1/code/sessions`
/// matched that mount and went to `chatgpt.com` carrying the Anthropic OAuth
/// token — a 401 the client reported as "Authentication failed", and a
/// credential sent to a third party.
///
/// So only mounts that would send the request to the host the client asked
/// for are candidates, judged by where [`route_for`] would actually send it:
/// under a subscription that is the override's host, not `base_url`. When none
/// matches the path, the request goes to the host it was meant for, unchanged
/// and uncompressed. `default_upstream` is not consulted: a catch-all is a
/// guess about destinations, and an intercepted request has no need of one.
pub fn match_upstream_for_origin<'a>(
    config: &'a ProxyConfig,
    host: &str,
    port: u16,
    path: &str,
    subscription: bool,
) -> Cow<'a, Upstream> {
    let on_origin = config
        .upstreams
        .iter()
        .filter(|upstream| sends_to(upstream, subscription, host, port));
    match longest_prefix(on_origin, path) {
        Some(upstream) => Cow::Borrowed(upstream),
        None => Cow::Owned(passthrough_to(host, port)),
    }
}

/// Name of the mount an unmatched intercepted request is given, as it appears
/// in logs and stats rows.
pub const INTERCEPT_PASSTHROUGH: &str = "intercept-passthrough";

/// The mount an intercepted request falls back to: its own origin, path kept,
/// credentials forwarded, nothing rewritten.
fn passthrough_to(host: &str, port: u16) -> Upstream {
    let authority = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let base_url = if port == 443 {
        format!("https://{authority}")
    } else {
        format!("https://{authority}:{port}")
    };
    Upstream {
        name: INTERCEPT_PASSTHROUGH.to_string(),
        base_url,
        api_family: "passthrough".to_string(),
        forward_auth: true,
        ..Default::default()
    }
}

/// Whether `upstream` would send a request to `host:port`.
fn sends_to(upstream: &Upstream, subscription: bool, host: &str, port: u16) -> bool {
    let base = upstream
        .subscription
        .as_ref()
        .filter(|_| subscription)
        .map(|over| over.base_url.as_str())
        .unwrap_or(&upstream.base_url);
    let Ok(uri) = base.parse::<http::Uri>() else {
        return false;
    };
    let Some(base_host) = uri.host() else {
        return false;
    };
    let default_port = match uri.scheme_str() {
        Some("http") => 80,
        _ => 443,
    };
    base_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .eq_ignore_ascii_case(host)
        && uri.port_u16().unwrap_or(default_port) == port
}

/// The mount with the longest prefix that matches `path`, earliest first on a
/// tie.
fn longest_prefix<'a>(
    upstreams: impl Iterator<Item = &'a Upstream>,
    path: &str,
) -> Option<&'a Upstream> {
    upstreams
        .filter(|upstream| {
            let prefix = mount_prefix(upstream);
            prefix.is_empty()
                || path == prefix
                || path
                    .strip_prefix(prefix)
                    .is_some_and(|tail| tail.starts_with('/'))
        })
        .enumerate()
        // Ranked on the prefix that actually matched, not on the configured
        // spelling: `/v1` and `/v1/` name the same mount point, and letting a
        // trailing slash outrank its absence would decide between two mounts on
        // a character the match itself has already declared insignificant.
        .max_by_key(|(index, upstream)| (mount_prefix(upstream).len(), std::cmp::Reverse(*index)))
        .map(|(_, upstream)| upstream)
}

/// Whether `path` has a `.` or `..` segment, as the URL parser that builds the
/// upstream request will read it.
///
/// A mount is chosen on the path as it arrived, and the upstream URL is then
/// built by a parser that resolves dot segments: `/v1/messages/../files`
/// matched the mount at `/v1/messages`, was given that mount's credential,
/// and was sent to `/v1/files`. The same step climbs out of a `base_url` that
/// carries a path of its own. No client that means well sends one -- every
/// HTTP library resolves them before the request leaves -- so the path is
/// refused rather than normalised here and matched again.
///
/// The parser also reads `%2e` as a dot and, for http, a backslash as a
/// slash, so both are read that way here.
pub fn has_dot_segment(path: &str) -> bool {
    path.split(['/', '\\']).any(|segment| {
        let mut dots = 0;
        let mut rest = segment;
        while !rest.is_empty() {
            if let Some(after) = rest.strip_prefix('.') {
                rest = after;
            } else if let Some(after) = rest
                .strip_prefix("%2e")
                .or_else(|| rest.strip_prefix("%2E"))
            {
                rest = after;
            } else {
                return false;
            }
            dots += 1;
        }
        dots == 1 || dots == 2
    })
}

/// Build the route for a matched upstream.
///
/// `subscription` selects the upstream's [`SubscriptionUpstream`] override when
/// it has one: the same body belongs to a different host and a different path
/// depending on how the caller pays, and only the credential says which.
pub fn route_for<'a>(
    upstream: &'a Upstream,
    path: &str,
    query: Option<&str>,
    subscription: bool,
) -> Route<'a> {
    let over = upstream.subscription.as_ref().filter(|_| subscription);
    let forwarded = match over {
        Some(over) => subscription_path(upstream, over, path),
        None => forwarded_path(upstream, path),
    };
    let base = over
        .map(|o| o.base_url.as_str())
        .unwrap_or(&upstream.base_url)
        .trim_end_matches('/');
    let mut url = format!("{base}{forwarded}");
    if let Some(query) = query.filter(|q| !q.is_empty()) {
        url.push('?');
        url.push_str(query);
    }
    Route {
        upstream,
        url,
        path: forwarded,
    }
}

/// The path a subscription caller's request takes upstream.
///
/// The mount prefix is replaced rather than stripped: what follows it is the
/// endpoint the client asked for, and the provider keeps that part intact under
/// both credentials — it is only the prefix in front of it that moves.
fn subscription_path(upstream: &Upstream, over: &SubscriptionUpstream, path: &str) -> String {
    if over.rewrite_prefix.is_empty() {
        return forwarded_path(upstream, path);
    }
    let rest = path.strip_prefix(mount_prefix(upstream)).unwrap_or(path);
    let prefix = over.rewrite_prefix.trim_end_matches('/');
    if rest.starts_with('/') {
        format!("{prefix}{rest}")
    } else {
        format!("{prefix}/{rest}")
    }
}

/// The mount point a prefix names, with a trailing slash removed.
///
/// One spelling, used by the match, the ranking and the strip alike. They used
/// to disagree: the match trimmed the slash and the strip did not, so a mount
/// written `/ollama/` matched the bare path `/ollama` and then failed to strip
/// anything from it — forwarding the mount prefix to a provider that has never
/// heard of it.
fn mount_prefix(upstream: &Upstream) -> &str {
    upstream.path_prefix.trim_end_matches('/')
}

/// The path the upstream sees.
///
/// Stripping a prefix must not produce a relative path: `/ollama/` with
/// `strip_prefix` leaves nothing at all, and a URL built from that would point
/// at the upstream's root rather than at the endpoint the client asked for.
fn forwarded_path(upstream: &Upstream, path: &str) -> String {
    let prefix = mount_prefix(upstream);
    if !upstream.strip_prefix || prefix.is_empty() {
        return path.to_string();
    }
    let rest = path.strip_prefix(prefix).unwrap_or(path);
    if rest.starts_with('/') {
        rest.to_string()
    } else {
        format!("/{rest}")
    }
}

#[cfg(test)]
#[path = "route_tests.rs"]
mod tests;
