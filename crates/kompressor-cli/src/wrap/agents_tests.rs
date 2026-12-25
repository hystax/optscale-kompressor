use super::*;

#[test]
fn a_gui_tool_is_wired_by_hand_and_never_launched() {
    let cursor = Agent::find("cursor").expect("cursor is in the catalogue");
    let Wiring::Manual { where_ } = cursor.wiring else {
        panic!("cursor cannot be launched: it is an editor, not a CLI");
    };
    assert!(
        where_.contains("Base URL"),
        "the instruction has to name the setting, got {where_:?}"
    );
    // The proxy must still be reachable for the endpoint the user pastes.
    assert_eq!(cursor.providers, &[Provider::OpenAi]);
    // …and the URL handed over is the one an OpenAI-style client wants:
    // Cursor appends /chat/completions to it.
    assert_eq!(cursor.env, &[("OPENAI_BASE_URL", Endpoint::V1)]);
    // Both facts, because either alone misleads: the key is what makes it
    // work, and the subscription is what most readers actually have.
    let note = cursor.note.expect("the precondition must be stated");
    assert!(
        note.contains("own OpenAI API key"),
        "the condition under which this works at all must be stated"
    );
    assert!(
        note.contains("subscription"),
        "and the case in which it cannot work, which is the common one"
    );
}

#[test]
fn the_cursor_cli_is_listed_as_incompatible_rather_than_omitted() {
    // Measured against 2026.09.23-86fc751: Connect RPC, protobuf bodies,
    // `/aiserver.v1.*` paths. Leaving it out of the catalogue is worse than
    // saying so — `wrap` would answer "unknown agent" and recommend
    // `--env`, which points a tool at a proxy that 404s every request.
    let cli = Agent::find("cursor-agent").expect("the CLI is in the catalogue");
    let Wiring::Unsupported { why } = cli.wiring else {
        panic!("cursor-agent speaks protobuf; it cannot be wrapped");
    };
    assert!(why.contains("protobuf"), "the reason has to be the reason");
    assert!(
        why.contains("wrap cursor"),
        "and it has to point at the thing that does work"
    );
    assert!(cli.env.is_empty(), "no variable would help");
    assert!(cli.providers.is_empty(), "no upstream would help either");
}

#[test]
fn the_editor_and_the_cli_are_different_entries() {
    // They are different products with different protocols, and conflating
    // them is how a user ends up pasting a URL that cannot work.
    let editor = Agent::find("cursor").unwrap();
    let cli = Agent::find("cursor-agent").unwrap();
    assert!(matches!(editor.wiring, Wiring::Manual { .. }));
    assert!(matches!(cli.wiring, Wiring::Unsupported { .. }));
}

#[test]
fn claude_is_told_to_keep_deferring_tool_schemas() {
    // The custom base URL is what triggers it: Claude Code inlines every
    // MCP and system tool schema into its context window when it sees one
    // and ENABLE_TOOL_SEARCH is unset. A compression proxy that inflates
    // the prompt it was pointed at is worse than no proxy.
    let claude = Agent::find("claude").expect("claude is in the catalogue");
    assert_eq!(claude.fixed_env, &[("ENABLE_TOOL_SEARCH", "true")]);
    let note = claude.note.expect("the side effects must be stated");
    assert!(
        note.contains("remote-control"),
        "the feature the base URL silently disables has to be named"
    );
    assert!(
        note.contains("per block, not per message"),
        "and the note must not still say a wrapped session compresses nothing"
    );
}

#[test]
fn only_claude_carries_a_fixed_variable() {
    // `fixed_env` is for a variable a tool needs *because* it is proxied,
    // not a convenient place to set defaults. One entry needs one today.
    for agent in AGENTS.iter().filter(|a| a.name != "claude") {
        assert!(
            agent.fixed_env.is_empty(),
            "{} sets a fixed variable with no reason recorded",
            agent.name
        );
    }
}

#[test]
fn a_tool_server_is_only_offered_to_an_agent_that_can_be_handed_one() {
    // The claim in `McpWiring::Flag` is that the flag exists and takes a
    // path. Getting it wrong is not a silent failure — the agent refuses an
    // unknown argument and never starts — but it is a failure in the one
    // command whose job is to launch it, so the catalogue keeps the claim
    // narrow: today exactly one entry has been measured.
    for agent in AGENTS.iter().filter(|a| a.name != "claude") {
        assert!(
            agent.mcp.is_none(),
            "{} offers a tool server on a flag nobody measured",
            agent.name
        );
    }
    assert_eq!(
        Agent::find("claude").unwrap().mcp,
        Some(McpWiring::Flag {
            flag: "--mcp-config"
        })
    );
}

#[test]
fn an_unsupported_agent_is_never_handed_a_tool_server() {
    // An entry that cannot be wrapped at all must not acquire a launch-time
    // side effect through this field: `Unsupported` short-circuits before
    // anything runs, so a registration written for one would be a file
    // written for a session that never happens.
    for agent in AGENTS
        .iter()
        .filter(|a| matches!(a.wiring, Wiring::Unsupported { .. } | Wiring::Manual { .. }))
    {
        assert!(
            agent.mcp.is_none(),
            "{} is never launched, so it can carry no command-line offer",
            agent.name
        );
    }
}

#[test]
fn every_other_agent_still_launches() {
    // The new enum defaults nothing: an entry that forgot to say how it is
    // wired would not compile, but one that said `Manual` by accident would
    // silently stop launching. This is the guard for the second.
    for agent in AGENTS.iter().filter(|a| !a.name.starts_with("cursor")) {
        assert_eq!(
            agent.wiring,
            Wiring::Launch,
            "{} should still be launched",
            agent.name
        );
    }
}

#[test]
fn the_two_url_shapes_differ_only_in_the_version_segment() {
    assert_eq!(Endpoint::Root.url(8817), "http://127.0.0.1:8817");
    assert_eq!(Endpoint::V1.url(8817), "http://127.0.0.1:8817/v1");
}

#[test]
fn anthropic_is_matched_before_openai() {
    // `/v1` as a prefix also matches `/v1/messages`, and the proxy takes the
    // first upstream that matches — so this ordering is the whole reason a
    // Messages request does not end up at OpenAI.
    let both = upstreams_for(&[Provider::OpenAi, Provider::Anthropic]);
    assert_eq!(both.len(), 2);
    assert_eq!(both[0].name, "anthropic");
    assert_eq!(both[0].path_prefix, "/v1/messages");
    assert_eq!(both[1].name, "openai");
    assert!(
        both[1].path_prefix.len() < both[0].path_prefix.len(),
        "the broader prefix must come second"
    );
}

#[test]
fn a_single_provider_agent_mounts_only_what_it_needs() {
    let one = upstreams_for(&[Provider::Anthropic]);
    assert_eq!(one.len(), 1, "no upstream the agent cannot reach");
    assert_eq!(one[0].name, "anthropic");
}

#[test]
fn every_catalogue_entry_declares_an_upstream_for_every_variable_it_sets() {
    // An agent pointed at the proxy for a provider the proxy cannot route is
    // the silent failure this catalogue exists to prevent: the request
    // arrives and 404s instead of reaching the model.
    //
    // An `Unsupported` entry is exempt and has to be: it mounts nothing on
    // purpose, because the whole claim it makes is that no mount would
    // help. It is refused before a proxy is started at all.
    for agent in AGENTS
        .iter()
        .filter(|a| !matches!(a.wiring, Wiring::Unsupported { .. }))
    {
        assert!(
            !agent.providers.is_empty(),
            "{} mounts no upstream",
            agent.name
        );
        // A config-file agent sets no variable by design, so the count can
        // only be checked where variables are the mechanism.
        if agent.config.is_none() {
            assert_eq!(
                agent.env.len(),
                agent.providers.len(),
                "{}: every base URL needs a provider behind it",
                agent.name
            );
        }
    }
}

#[test]
fn every_catalogue_entry_is_wired_to_the_proxy_somehow() {
    // The one thing an entry must never be is inert. An agent with neither
    // a variable nor a config file would start a proxy, run the tool, and
    // let it talk to the provider directly — which is precisely the
    // outcome this command exists to prevent, and it prints no error.
    //
    // Two wirings are inert by design and say so: `Manual` is wired by the
    // user's own hands, `Unsupported` is not wired because it cannot be.
    // The invariant is about entries that *claim* to route traffic.
    for agent in AGENTS {
        match agent.wiring {
            Wiring::Manual { .. } | Wiring::Unsupported { .. } => continue,
            Wiring::Launch => assert!(
                !agent.env.is_empty() || agent.config.is_some(),
                "{} is wired to the proxy by nothing at all",
                agent.name
            ),
        }
    }
}

#[test]
fn opencode_is_configured_and_never_handed_a_base_url_variable() {
    // Measured on 2.2.4: either variable makes that provider's models
    // "unavailable" and nothing is sent. The old entry set one.
    let opencode = Agent::find("opencode").expect("opencode is in the catalogue");
    assert!(opencode.env.is_empty());
    assert_eq!(opencode.config, Some(ConfigFile::OpenCode));
    assert_eq!(
        opencode.providers,
        &[Provider::Anthropic, Provider::OpenAi, Provider::OpenCodeZen]
    );
    let note = opencode.note.expect("the wiring must be explained");
    assert!(note.contains("--attach") && note.contains("Desktop"));
}

#[test]
fn the_zen_mount_serves_both_tiers_without_shadowing_openai() {
    let ups = upstreams_for(&[Provider::Anthropic, Provider::OpenAi, Provider::OpenCodeZen]);
    let names: Vec<&str> = ups.iter().map(|u| u.name.as_str()).collect();
    assert_eq!(names, ["anthropic", "openai", "opencode-zen"]);
    let zen = &ups[2];
    assert_eq!(zen.base_url, "https://opencode.ai");
    assert!(!zen.strip_prefix, "the relay expects /zen/... unchanged");
    let proxy = kompressor_core::config::ProxyConfig {
        upstreams: ups.clone(),
        ..Default::default()
    };
    let pick =
        |path: &str| kompressor_proxy::route::match_upstream(&proxy, path).map(|u| u.name.clone());
    assert_eq!(
        pick("/zen/go/v1/chat/completions").as_deref(),
        Some("opencode-zen")
    );
    assert_eq!(pick("/zen/v1/messages").as_deref(), Some("opencode-zen"));
    assert_eq!(pick("/v1/responses").as_deref(), Some("openai"));
    assert_eq!(pick("/v1/messages").as_deref(), Some("anthropic"));
}

#[test]
fn the_openai_mount_can_follow_a_subscription_caller() {
    // Codex under a ChatGPT plan sends the same body to a different host.
    // Without this the request is forwarded to api.openai.com, 404s, and
    // Codex concludes the subscription session is invalid.
    let openai = Provider::OpenAi.upstream();
    let over = openai
        .subscription
        .expect("the OpenAI mount must know where a subscriber's traffic goes");
    assert_eq!(over.base_url, "https://chatgpt.com");
    assert_eq!(over.rewrite_prefix, "/backend-api/codex");
}

#[test]
fn env_overrides_parse_or_explain_themselves() {
    assert_eq!(
        parse_env_override("MY_BASE=v1").unwrap(),
        ("MY_BASE".to_string(), Endpoint::V1)
    );
    assert_eq!(
        parse_env_override(" SPACED = root ").unwrap(),
        ("SPACED".to_string(), Endpoint::Root)
    );
    assert!(parse_env_override("NOSHAPE").is_err());
    assert!(parse_env_override("=root").is_err());
    let message = parse_env_override("X=https://example").unwrap_err();
    assert!(
        message.contains("root") && message.contains("v1"),
        "the error has to say what the valid shapes are: {message}"
    );
}

/// A wrong binary name fails in the loudest possible way — `wrap` aborts
/// with "not on PATH" before the agent ever starts — and is invisible to
/// every other test here, because they all check the catalogue against
/// itself. `opencode` shipped as `opencode-cli` for exactly that reason.
///
/// Every agent's executable is currently its own name. If you add one where
/// that is not true, put it in `RENAMED` *and check the spelling against
/// the tool you are naming*, because nothing else will.
#[test]
fn an_agents_binary_is_its_name_unless_it_is_listed_otherwise() {
    const RENAMED: &[(&str, &str)] = &[];
    for agent in AGENTS {
        let expected = RENAMED
            .iter()
            .find(|(name, _)| *name == agent.name)
            .map(|(_, binary)| *binary)
            .unwrap_or(agent.name);
        assert_eq!(
            agent.binary, expected,
            "{}: the catalogue launches {:?}; add it to RENAMED if that is \
                 deliberate",
            agent.name, agent.binary
        );
    }
}

#[test]
fn a_binary_name_is_a_bare_executable_not_a_path_or_a_command_line() {
    for agent in AGENTS {
        assert!(
            !agent.binary.is_empty()
                && !agent.binary.contains('/')
                && !agent.binary.contains(char::is_whitespace),
            "{}: {:?} is not something PATH lookup can find",
            agent.name,
            agent.binary
        );
    }
}

#[test]
fn names_are_unique_so_lookup_is_unambiguous() {
    let mut names: Vec<&str> = AGENTS.iter().map(|a| a.name).collect();
    names.sort_unstable();
    let count = names.len();
    names.dedup();
    assert_eq!(names.len(), count, "duplicate agent name");
    assert!(Agent::find("claude").is_some());
    assert!(Agent::find("opencode").is_some());
    assert!(Agent::find("nope").is_none());
}
