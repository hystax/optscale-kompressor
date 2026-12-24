//! Which agent CLIs can be wrapped, and how each one is pointed at the proxy.
//!
//! Every coding agent already knows how to talk to OpenAI or Anthropic. None of
//! them knows what a compression proxy is, and none of them needs to: each one
//! reads a base-URL environment variable, so wrapping is a matter of setting
//! that variable to this process's listener and launching the agent normally.
//!
//! The catalogue is deliberately short. An entry here is a claim that a
//! particular variable name works for a particular tool, and a wrong claim
//! fails in the worst possible way — the agent talks to the provider directly,
//! nothing is compressed, and no error is printed anywhere. So a tool earns an
//! entry only when its variable is unambiguous, and `Agent::generic` exists so
//! that anything not listed can still be wrapped by naming the variable at the
//! command line rather than by guessing on the user's behalf.
//!
//! # Config-file providers
//!
//! An entry claims the variable works, not that it works for every way the tool
//! can be configured. A provider whose base URL lives in the tool's own config
//! file beats any variable, so a wrap that only sets one routes nothing for it.
//! That is the silent failure above, reached by a different road, and it is why
//! `opencode` sets no variable at all: its providers are pointed at the proxy
//! through opencode's configuration instead — see [`opencode`].
//!
//! [`opencode`]: super::opencode

use kompressor_core::config::{SubscriptionUpstream, Upstream};

/// The shape of the URL an agent expects.
///
/// The difference is whose `/v1` it is. An Anthropic-style client is configured
/// with a host and appends `/v1/messages` itself; an OpenAI-style client is
/// configured with a URL that already ends in `/v1` and appends
/// `/chat/completions`. Handing either one the other's shape produces `/v1/v1/…`
/// or a bare `/messages`, and both 404 at the upstream rather than here.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Endpoint {
    /// `http://127.0.0.1:PORT`
    Root,
    /// `http://127.0.0.1:PORT/v1`
    V1,
}

impl Endpoint {
    pub(crate) fn url(self, port: u16) -> String {
        match self {
            Endpoint::Root => format!("http://127.0.0.1:{port}"),
            Endpoint::V1 => format!("http://127.0.0.1:{port}/v1"),
        }
    }
}

/// A provider the proxy has to be able to reach for a wrapped agent to work.
///
/// `upstreams` is empty in the default configuration, and an unmatched path is a
/// 404 — so a wrap that did not add these would start a proxy that refuses every
/// request the agent makes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Provider {
    Anthropic,
    OpenAi,
    /// OpenCode Zen and OpenCode Go: one host, `/zen/v1` and `/zen/go/v1`.
    OpenCodeZen,
}

impl Provider {
    fn upstream(self) -> Upstream {
        match self {
            // Ordered before OpenAI by `upstreams_for`: `/v1` as a prefix also
            // matches `/v1/messages`, and first match wins.
            Provider::Anthropic => Upstream {
                name: "anthropic".into(),
                path_prefix: "/v1/messages".into(),
                base_url: "https://api.anthropic.com".into(),
                api_family: "anthropic".into(),
                forward_auth: true,
                ..Default::default()
            },
            Provider::OpenAi => Upstream {
                name: "openai".into(),
                path_prefix: "/v1".into(),
                base_url: "https://api.openai.com".into(),
                api_family: "openai".into(),
                forward_auth: true,
                // A ChatGPT plan puts the same Responses body on a different
                // host under a different prefix, and only the credential says
                // which. Forwarding a subscriber to api.openai.com 404s, and
                // Codex reads a 404 there as an invalid session and stops
                // using the subscription at all — so the mount has to be able
                // to follow the caller.
                subscription: Some(SubscriptionUpstream {
                    base_url: "https://chatgpt.com".into(),
                    rewrite_prefix: "/backend-api/codex".into(),
                }),
                ..Default::default()
            },
            // One mount for both tiers and every wire shape behind them. Zen
            // serves Chat Completions, Responses and Messages under the same
            // prefix, and the family is read off the path's tail, so nothing
            // here has to know which model a session picked. The client's
            // `x-opencode-session` header rides through with the rest: the relay
            // answers 400 without it.
            Provider::OpenCodeZen => Upstream {
                name: "opencode-zen".into(),
                path_prefix: "/zen".into(),
                base_url: "https://opencode.ai".into(),
                api_family: "auto".into(),
                forward_auth: true,
                ..Default::default()
            },
        }
    }
}

/// A config file an agent must have edited because no variable reaches it.
///
/// An entry here is a much stronger claim than an environment variable: the
/// wrap edits a file the user owns, outside this repository. It is reserved
/// for tools that leave no alternative — see [`configfile`] for how the edit
/// is made reversible.
///
/// [`configfile`]: super::configfile
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ConfigFile {
    /// `$CODEX_HOME/config.toml`, or `~/.codex/config.toml`.
    Codex,
    /// opencode's configuration: `OPENCODE_CONFIG_CONTENT` for a session this
    /// command launches, the global `opencode.json` for `--attach`.
    OpenCode,
}

/// How a tool is pointed at the proxy.
///
/// Three of the four ways an agent can be wired up are automatic: set a
/// variable, edit a config file, or both. The fourth is not automatable at all,
/// and pretending otherwise is the failure this enum exists to prevent.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Wiring {
    /// Set the base-URL variables and run the binary. The default.
    Launch,
    /// Nothing to launch and nothing to edit: the tool is a GUI application
    /// configured by hand, so the wrap prints what to paste and holds the proxy
    /// up until Ctrl-C. `where_` names the settings page, because an
    /// instruction that does not say where to type it is not an instruction.
    Manual { where_: &'static str },
    /// This proxy cannot compress the tool, and an entry that says so is worth
    /// more than no entry at all.
    ///
    /// Without one, `wrap` answers "unknown agent" and points at
    /// `--env NAME=root|v1`, which for a tool that speaks another protocol sets
    /// a variable that either does nothing or breaks it — the silent failure
    /// this catalogue exists to avoid, reached by the helpful road.
    Unsupported { why: &'static str },
}

/// How an agent is offered the retrieval tools for the length of a session.
///
/// The proxy answers `optscale_kompressor_retrieve` in band, but only while a request is
/// passing through it. An agent holding a tool-server connection can resolve a
/// handle at any point in the session — see [`mcp`] for why that matters and
/// why this is deliberately not a durable registration.
///
/// [`mcp`]: super::mcp
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum McpWiring {
    /// The agent accepts a file of MCP server definitions on the command line,
    /// so the offer lasts exactly as long as the process does.
    ///
    /// An entry here is a claim that the flag exists and takes a path. A tool
    /// that does not have one gets `None`: registering it durably instead would
    /// trade a session-scoped offer for permanent residue in a file this
    /// command does not own, which is not a trade the user asked for.
    Flag { flag: &'static str },
}

/// One wrappable agent.
pub(crate) struct Agent {
    /// The name given to `kompressor wrap`.
    pub name: &'static str,
    /// The executable launched. Looked up on `PATH`.
    pub binary: &'static str,
    /// One line for `kompressor wrap --list`.
    pub about: &'static str,
    /// Base-URL variables to set, and the URL shape each wants.
    pub env: &'static [(&'static str, Endpoint)],
    /// Variables that are not URLs but that the tool needs set *because* it is
    /// being pointed at a proxy.
    ///
    /// Only ever set when absent from the environment: a value the user chose
    /// is a decision, and a wrap that silently overrode it would be changing
    /// behaviour it was not asked to change.
    pub fixed_env: &'static [(&'static str, &'static str)],
    /// Providers the proxy must be able to reach.
    pub providers: &'static [Provider],
    /// A config file to edit, for a tool no variable reaches.
    pub config: Option<ConfigFile>,
    /// How this tool is offered the retrieval tools, when it can be.
    pub mcp: Option<McpWiring>,
    /// How this tool reaches the proxy.
    pub wiring: Wiring,
    /// Printed after the variables, when setting them is known not to be
    /// enough for every version of the tool.
    ///
    /// The catalogue's promise is that a variable works. When a release breaks
    /// that promise the honest options are to drop the entry or to say so, and
    /// dropping it would take the versions that *do* work with it down too.
    pub note: Option<&'static str>,
}

/// The built-in catalogue.
///
/// Each variable below is the one the tool documents for pointing itself at an
/// API-compatible endpoint. Where a tool supports several providers, every
/// variable it might read is set, because which one it uses depends on the
/// model the user picked and the wrapper cannot see that choice.
pub(crate) const AGENTS: &[Agent] = &[
    Agent {
        name: "cursor-agent",
        binary: "cursor-agent",
        about: "Cursor Agent CLI — cannot be compressed (see below)",
        env: &[],
        providers: &[],
        fixed_env: &[],
        config: None,
        mcp: None,
        // Measured against 2026.09.23-86fc751 by pointing `--endpoint` at a
        // recording server: every call is Connect RPC carrying protobuf —
        // `content-type: application/proto`, `connect-protocol-version: 1`,
        // paths like `/aiserver.v1.ServerConfigService/GetServerConfig`. There
        // is no JSON message array for a wire walker to find and no OpenAI or
        // Anthropic shape to route, so the engine has nothing to read. Pointed
        // at the proxy for real, every path 404s and the agent stops with
        // `Error: [unimplemented]`.
        wiring: Wiring::Unsupported {
            why: "cursor-agent talks to Cursor's own API over Connect RPC with protobuf \
                  bodies, not the OpenAI or Anthropic JSON this proxy understands. There \
                  is nothing in those requests the engine can read, so wrapping it would \
                  route traffic through a proxy that cannot compress a byte of it — and \
                  in fact cannot answer it at all: the paths 404 and the agent stops with \
                  `[unimplemented]`. Cursor's *editor* can be pointed at this proxy when \
                  it is using your own API key: `kompressor wrap cursor`.",
        },
        note: None,
    },
    Agent {
        name: "cursor",
        // Never executed: `Wiring::Manual` short-circuits before any launch.
        // Named rather than left empty so `--list` and the error paths have
        // something truthful to print.
        binary: "cursor",
        about: "Cursor (GUI editor; base URL set by hand in Settings)",
        // Rendered into the instructions, not exported: Cursor is not a child
        // process of this command and never sees its environment.
        env: &[("OPENAI_BASE_URL", Endpoint::V1)],
        providers: &[Provider::OpenAi],
        fixed_env: &[],
        config: None,
        mcp: None,
        wiring: Wiring::Manual {
            where_: "Settings \u{2192} Models \u{2192} OpenAI API Key \u{2192} Override OpenAI Base URL",
        },
        note: Some(
            "REQUIRES your own OpenAI API key in Settings \u{2192} Models \u{2192} API Keys. \
             On a Cursor subscription every request goes to Cursor's own servers over \
             their protobuf API, which this proxy never sees and could not read if it \
             did — verified 2026-09-25 against a live editor: with the key field empty \
             and the override toggle off, no request reaches the proxy at all. Cursor \
             also cannot send custom headers, so a session is attributed to no project.",
        ),
    },
    Agent {
        name: "claude",
        binary: "claude",
        about: "Claude Code (Anthropic Messages)",
        env: &[("ANTHROPIC_BASE_URL", Endpoint::Root)],
        providers: &[Provider::Anthropic],
        // Claude Code stops deferring MCP and system tool schemas the moment
        // `ANTHROPIC_BASE_URL` is a custom host, and materialises every one of
        // them into its context window instead. For a compression proxy that is
        // the worst possible side effect: wrapping a session to make the prompt
        // smaller would make it larger, break sub-agents and force compaction.
        // Reported upstream by headroom as GH #746; the cure is to ask for the
        // server-side tool search explicitly.
        fixed_env: &[("ENABLE_TOOL_SEARCH", "true")],
        config: None,
        // Claude Code reads `--mcp-config FILE` in addition to its own
        // configuration, which is what lets the retrieval tools be offered for
        // the length of one session without writing to `~/.claude.json`.
        // Measured against 2.1.278. `--strict-mcp-config` is deliberately not
        // passed: that would suppress the user's own servers, and this command
        // is here to add a tool, not to take theirs away.
        mcp: Some(McpWiring::Flag {
            flag: "--mcp-config",
        }),
        wiring: Wiring::Launch,
        note: Some(
            "Claude Code pins its prompt with a trailing cache_control breakpoint. The \
             blocks after that breakpoint are still compressed — the frozen floor is per \
             block, not per message — but everything before it is cache-hot and is left \
             alone, so expect less than from a client that pins nothing. Two side effects \
             of the custom base URL, neither of them kompressor's doing: Claude Code \
             v2.1.196 and newer disable `/remote-control` while it is set, and \
             ENABLE_TOOL_SEARCH is set to true on your behalf so it keeps deferring tool \
             schemas rather than inlining every one.",
        ),
    },
    Agent {
        name: "codex",
        binary: "codex",
        about: "OpenAI Codex CLI (OpenAI Responses), via a -c flag or its config file",
        // Deliberately empty. Codex ignores OPENAI_BASE_URL — measured on
        // 0.155.1, where a wrapped session sent every request straight to the
        // provider — and setting a variable nothing reads is how this command
        // fails without saying so. The config file does the work instead.
        env: &[],
        providers: &[Provider::OpenAi],
        fixed_env: &[],
        config: Some(ConfigFile::Codex),
        mcp: None,
        wiring: Wiring::Launch,
        note: Some(
            "codex ignores OPENAI_BASE_URL, so it is pointed at the proxy with \
             `-c openai_base_url` under a ChatGPT login, and with a block in its \
             config file under an API key. That block is removed when this session \
             exits; `kompressor unwrap codex` removes one left behind.",
        ),
    },
    Agent {
        name: "opencode",
        binary: "opencode",
        about: "opencode CLI/TUI and Desktop (openai, anthropic, OpenCode Zen and Go), via its config",
        // Deliberately empty, like codex. Measured on 2.2.4: OPENAI_BASE_URL or
        // ANTHROPIC_BASE_URL in the environment makes every model of that
        // provider "unavailable", and nothing is sent at all.
        env: &[],
        providers: &[Provider::Anthropic, Provider::OpenAi, Provider::OpenCodeZen],
        fixed_env: &[],
        config: Some(ConfigFile::OpenCode),
        mcp: None,
        wiring: Wiring::Launch,
        note: Some(
            "opencode is pointed at the proxy through its own configuration, not the \
             environment. A launched session runs with --standalone so its private server \
             sees the overlay. OpenCode Desktop, and a TUI already attached to the background \
             service, are reached with `kompressor wrap opencode --attach`, which edits the \
             global opencode.json and reloads the service; `kompressor unwrap opencode` \
             restores a file left behind. A provider whose baseURL you set yourself is left \
             alone and not compressed.",
        ),
    },
    Agent {
        name: "aider",
        binary: "aider",
        about: "aider (OpenAI Chat or Anthropic Messages, by model)",
        env: &[
            ("OPENAI_API_BASE", Endpoint::V1),
            ("ANTHROPIC_API_BASE", Endpoint::Root),
        ],
        providers: &[Provider::Anthropic, Provider::OpenAi],
        fixed_env: &[],
        config: None,
        mcp: None,
        wiring: Wiring::Launch,
        note: None,
    },
];

impl Agent {
    /// Look up an agent by name.
    pub(crate) fn find(name: &str) -> Option<&'static Agent> {
        AGENTS.iter().find(|agent| agent.name == name)
    }

    /// The catalogue as a `name — about` listing.
    pub(crate) fn listing() -> String {
        let width = AGENTS.iter().map(|a| a.name.len()).max().unwrap_or(0);
        AGENTS
            .iter()
            .map(|a| format!("  {:width$}  {}", a.name, a.about, width = width))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// The upstreams a set of providers needs, in match order.
///
/// Anthropic first, always: its `/v1/messages` is a strict extension of the
/// OpenAI mount's `/v1`, so the order is what keeps a Messages request from
/// being forwarded to OpenAI.
pub(crate) fn upstreams_for(providers: &[Provider]) -> Vec<Upstream> {
    let mut out = Vec::new();
    for provider in [Provider::Anthropic, Provider::OpenAi, Provider::OpenCodeZen] {
        if providers.contains(&provider) {
            out.push(provider.upstream());
        }
    }
    out
}

/// Parse a `--env NAME=root|v1` override into a catalogue-shaped entry.
pub(crate) fn parse_env_override(spec: &str) -> Result<(String, Endpoint), String> {
    let (name, shape) = spec
        .split_once('=')
        .ok_or_else(|| format!("expected NAME=root or NAME=v1, got {spec:?}"))?;
    let name = name.trim();
    if name.is_empty() {
        return Err(format!("no variable name in {spec:?}"));
    }
    let shape = match shape.trim() {
        "root" => Endpoint::Root,
        "v1" => Endpoint::V1,
        other => {
            return Err(format!(
                "unknown URL shape {other:?} in {spec:?}: use `root` for a host \
                 the client appends /v1/… to, or `v1` for a URL that already ends in /v1"
            ));
        }
    };
    Ok((name.to_string(), shape))
}

#[cfg(test)]
#[path = "agents_tests.rs"]
mod tests;
