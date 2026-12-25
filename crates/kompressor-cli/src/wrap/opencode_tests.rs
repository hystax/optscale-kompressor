use super::*;

struct Scratch(PathBuf);
impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir =
            std::env::temp_dir().join(format!("kompressor-opencode-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
    fn target(&self) -> Target {
        Target::in_dir(&self.0)
    }
    fn json(&self) -> PathBuf {
        self.0.join("opencode.json")
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn object(text: &str) -> Map<String, Value> {
    serde_json::from_str::<Value>(text)
        .unwrap()
        .as_object()
        .cloned()
        .unwrap()
}

fn at(map: &Map<String, Value>, key: &str) -> Option<String> {
    get_path(map, key)
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[test]
fn jsonc_comments_and_trailing_commas_are_stripped_but_strings_are_not() {
    let text = r#"// leading
        {
          /* block */ "a": "http://x//not-a-comment", // tail
          "b": ["/* kept */", 1,],
          "c": {"d": "\"quoted\" // still a string",},
        }"#;
    let parsed: Value = serde_json::from_str(&strip_jsonc(text)).expect("parses once stripped");
    assert_eq!(parsed["a"], "http://x//not-a-comment");
    assert_eq!(parsed["b"][0], "/* kept */");
    assert_eq!(parsed["c"]["d"], "\"quoted\" // still a string");
}

#[test]
fn our_url_is_recognised_on_any_port_and_only_on_its_own_path() {
    assert!(is_ours("openai", "http://127.0.0.1:8817/v1"));
    assert!(is_ours("opencode-go", "http://127.0.0.1:9/zen/go/v1"));
    assert!(!is_ours("opencode-go", "http://127.0.0.1:8817/v1"));
    // Someone else's local gateway is not ours just for being local.
    assert!(!is_ours("openai", "http://127.0.0.1:4000/openai/v1"));
    assert!(!is_ours("openai", "http://localhost:8817/v1"));
    assert!(!is_ours("openai", "https://gateway.example/v1"));
    assert!(!is_ours("custom", "http://127.0.0.1:8817/v1"));
}

#[test]
fn the_launch_overlay_routes_every_provider_and_pins_openai_to_http() {
    let (text, routing) = launch_content(8817, None, &[]).unwrap();
    let content = object(&text);
    assert_eq!(
        at(&content, "providers.openai.settings.baseURL").as_deref(),
        Some("http://127.0.0.1:8817/v1")
    );
    assert_eq!(
        at(&content, "providers.anthropic.settings.baseURL").as_deref(),
        Some("http://127.0.0.1:8817/v1")
    );
    assert_eq!(
        at(&content, "providers.opencode.settings.baseURL").as_deref(),
        Some("http://127.0.0.1:8817/zen/v1")
    );
    assert_eq!(
        at(&content, "providers.opencode-go.settings.baseURL").as_deref(),
        Some("http://127.0.0.1:8817/zen/go/v1")
    );
    // Without it the main turn goes over a WebSocket, unmeasured and with
    // no retrieve loop.
    assert_eq!(
        at(&content, "providers.openai.settings.transport").as_deref(),
        Some("http")
    );
    assert_eq!(routing.routed.len(), PROVIDERS.len());
    assert!(routing.kept.is_empty());
}

#[test]
fn a_provider_the_user_routed_is_left_where_they_put_it() {
    // A gateway in either spelling. Overriding it would send the gateway's
    // key to the vendor.
    let files = [
        object(r#"{"provider":{"openai":{"options":{"baseURL":"https://gw.example/v1"}}}}"#),
        object(r#"{"providers":{"anthropic":{"settings":{"baseURL":"https://a.example"}}}}"#),
    ];
    let (text, routing) = launch_content(8817, None, &files).unwrap();
    let content = object(&text);
    assert_eq!(at(&content, "providers.openai.settings.baseURL"), None);
    assert_eq!(at(&content, "providers.openai.settings.transport"), None);
    assert_eq!(at(&content, "providers.anthropic.settings.baseURL"), None);
    assert_eq!(routing.routed, vec!["opencode", "opencode-go"]);
    assert_eq!(
        routing.kept,
        vec![
            ("openai", "https://gw.example/v1".to_string()),
            ("anthropic", "https://a.example".to_string())
        ]
    );
}

#[test]
fn a_url_left_by_another_wrap_is_not_mistaken_for_a_gateway() {
    let files = [object(
        r#"{"providers":{"openai":{"settings":{"baseURL":"http://127.0.0.1:9999/v1"}}}}"#,
    )];
    let (_, routing) = launch_content(8817, None, &files).unwrap();
    assert!(routing.kept.is_empty());
    assert!(routing.routed.contains(&"openai"));
}

#[test]
fn existing_config_content_is_extended_not_replaced() {
    let existing = r#"{"model":"anthropic/x", "providers":{"opencode":{"settings":{"baseURL":"https://mine/zen/v1"}}}}"#;
    let (text, routing) = launch_content(8817, Some(existing), &[]).unwrap();
    let content = object(&text);
    assert_eq!(content["model"], "anthropic/x");
    assert_eq!(
        at(&content, "providers.opencode.settings.baseURL").as_deref(),
        Some("https://mine/zen/v1")
    );
    assert!(!routing.routed.contains(&"opencode"));
    assert!(launch_content(8817, Some("not json"), &[]).is_err());
}

#[test]
fn a_launch_runs_standalone_unless_told_where_the_server_is() {
    assert_eq!(launch_args(&[]).unwrap(), vec!["--standalone"]);
    let run: Vec<String> = ["run", "--format", "json", "hi"].map(String::from).to_vec();
    assert_eq!(launch_args(&run).unwrap(), vec!["--standalone"]);
    let already = vec!["--standalone".to_string()];
    assert!(launch_args(&already).unwrap().is_empty());
    for server in [
        vec!["--server".to_string(), "http://h".to_string()],
        vec!["--server=http://h".to_string()],
    ] {
        assert!(
            launch_args(&server).is_err(),
            "{server:?} bypasses the proxy"
        );
    }
    // A prompt that merely mentions the flag is not the flag.
    let prompt = vec!["run".into(), "--".into(), "--server".into()];
    assert!(launch_args(&prompt).is_ok());
}

#[test]
fn an_attach_writes_the_file_and_a_release_puts_it_back_byte_for_byte() {
    let scratch = Scratch::new("roundtrip");
    let original = "{\n    \"$schema\": \"https://opencode.ai/config.json\",\n    \"mcp\": {}\n}\n";
    std::fs::write(scratch.json(), original).unwrap();
    let target = scratch.target();

    let routing = claim(&target, 8817).unwrap();
    assert_eq!(routing.routed.len(), PROVIDERS.len());
    let during = object(&std::fs::read_to_string(scratch.json()).unwrap());
    assert_eq!(
        at(&during, "providers.opencode-go.settings.baseURL").as_deref(),
        Some("http://127.0.0.1:8817/zen/go/v1")
    );
    assert_eq!(during["$schema"], "https://opencode.ai/config.json");

    assert_eq!(release(&target, false).unwrap(), Released::Restored);
    assert_eq!(std::fs::read_to_string(scratch.json()).unwrap(), original);
    assert!(
        !target.owners_path().exists(),
        "no sidecar outlives the session"
    );
}

#[test]
fn a_file_that_did_not_exist_does_not_exist_afterwards() {
    let scratch = Scratch::new("absent");
    let target = scratch.target();
    claim(&target, 8817).unwrap();
    assert!(scratch.json().exists());
    release(&target, false).unwrap();
    assert!(!scratch.json().exists());
}

#[test]
fn the_users_gateway_and_transport_survive_an_attach() {
    let scratch = Scratch::new("gateway");
    std::fs::write(
        scratch.json(),
        r#"{"provider":{"anthropic":{"options":{"baseURL":"https://gw.example/v1"}}},
                "providers":{"openai":{"settings":{"transport":"websocket"}}}}"#,
    )
    .unwrap();
    let target = scratch.target();
    let routing = claim(&target, 8817).unwrap();
    assert_eq!(routing.kept.len(), 1);
    let during = object(&std::fs::read_to_string(scratch.json()).unwrap());
    assert_eq!(at(&during, "providers.anthropic.settings.baseURL"), None);
    assert_eq!(
        at(&during, "providers.openai.settings.transport").as_deref(),
        Some("websocket"),
        "a transport the user chose is not overridden"
    );
    assert_eq!(
        at(&during, "providers.openai.settings.baseURL").as_deref(),
        Some("http://127.0.0.1:8817/v1")
    );
    release(&target, false).unwrap();
    let after = object(&std::fs::read_to_string(scratch.json()).unwrap());
    assert_eq!(at(&after, "providers.openai.settings.baseURL"), None);
    assert_eq!(
        at(&after, "providers.openai.settings.transport").as_deref(),
        Some("websocket")
    );
    assert_eq!(
        at(&after, "provider.anthropic.options.baseURL").as_deref(),
        Some("https://gw.example/v1")
    );
}

#[test]
fn an_edit_made_during_the_session_is_kept_when_ours_are_removed() {
    let scratch = Scratch::new("midsession");
    std::fs::write(scratch.json(), r#"{"theme":"dark"}"#).unwrap();
    let target = scratch.target();
    claim(&target, 8817).unwrap();
    let mut during = object(&std::fs::read_to_string(scratch.json()).unwrap());
    during.insert("theme".into(), Value::String("light".into()));
    // And one of ours, repointed by the user mid-session: theirs now.
    set_path(
        &mut during,
        "providers.anthropic.settings.baseURL",
        Some("https://picked.example/v1".into()),
    );
    write_map(&scratch.json(), &during).unwrap();

    release(&target, false).unwrap();
    let after = object(&std::fs::read_to_string(scratch.json()).unwrap());
    assert_eq!(after["theme"], "light");
    assert_eq!(
        at(&after, "providers.anthropic.settings.baseURL").as_deref(),
        Some("https://picked.example/v1")
    );
    assert_eq!(at(&after, "providers.openai.settings.baseURL"), None);
    assert_eq!(at(&after, "providers.opencode-go.settings.baseURL"), None);
}

#[test]
fn a_commented_file_is_refused_rather_than_stripped() {
    let scratch = Scratch::new("jsonc");
    let path = scratch.0.join("opencode.jsonc");
    let text = "// my notes\n{\"theme\": \"dark\",}\n";
    std::fs::write(&path, text).unwrap();
    let target = scratch.target();
    assert_eq!(
        target.path, path,
        "the jsonc file wins, so it is the one to edit"
    );
    assert!(claim(&target, 8817).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn a_second_session_keeps_the_file_until_the_last_one_leaves() {
    let scratch = Scratch::new("second");
    let original = r#"{"theme":"dark"}"#;
    std::fs::write(scratch.json(), original).unwrap();
    let target = scratch.target();

    claim(&target, 8817).unwrap();
    // Session one is someone else, still alive.
    let owners_path = target.owners_path();
    let mut owners = read_owners(&owners_path);
    let file = owners.keys.get_mut(FILE_KEY).unwrap();
    // pid 1 exists and is not us; no start time, so liveness is by pid.
    file.holders[0] = serde_json::from_str(r#"{"pid":1,"port":8817}"#).unwrap();
    write_owners(&owners_path, &owners).unwrap();

    claim(&target, 8818).unwrap();
    assert_eq!(release(&target, false).unwrap(), Released::StillInUse);
    let during = object(&std::fs::read_to_string(scratch.json()).unwrap());
    assert!(at(&during, "providers.openai.settings.baseURL").is_some());

    assert_eq!(release(&target, true).unwrap(), Released::Restored);
    assert_eq!(
        std::fs::read_to_string(scratch.json()).unwrap(),
        original,
        "the original is the pre-wrap file, not the first session's"
    );
}

#[test]
fn a_killed_sessions_leftovers_are_restored_to_the_true_original() {
    let scratch = Scratch::new("killed");
    let original = r#"{"theme":"dark"}"#;
    std::fs::write(scratch.json(), original).unwrap();
    let target = scratch.target();
    claim(&target, 8817).unwrap();
    // Killed: its holder is a process that no longer exists.
    let owners_path = target.owners_path();
    let mut owners = read_owners(&owners_path);
    owners.keys.get_mut(FILE_KEY).unwrap().holders[0].pid = u32::MAX - 1;
    write_owners(&owners_path, &owners).unwrap();

    // A new session walks in on the dead one's file and leaves cleanly.
    claim(&target, 8818).unwrap();
    release(&target, false).unwrap();
    assert_eq!(std::fs::read_to_string(scratch.json()).unwrap(), original);
}

#[test]
fn releasing_what_was_never_claimed_is_not_an_error() {
    let scratch = Scratch::new("never");
    assert_eq!(release(&scratch.target(), true).unwrap(), Released::NotOurs);
}
