use super::*;

struct Scratch(PathBuf);
impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "kompressor-configfile-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
    fn target(&self, port: u16) -> Target {
        Target::codex_for(port, &self.0, CodexAuth::ApiKey)
    }
    fn write_auth(&self, mode: &str) {
        std::fs::write(
            self.0.join("auth.json"),
            format!("{{\"auth_mode\":\"{mode}\",\"tokens\":{{}}}}"),
        )
        .unwrap();
    }
    fn write(&self, content: &str) {
        std::fs::write(self.0.join("config.toml"), content).unwrap();
    }
    fn read(&self) -> String {
        std::fs::read_to_string(self.0.join("config.toml")).unwrap_or_default()
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An environment holding exactly `vars`.
fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<std::ffi::OsString> {
    let vars: Vec<(String, String)> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.into())
}

#[test]
fn codex_home_is_honoured_over_everything() {
    let env = env_of(&[
        ("CODEX_HOME", "/opt/codex"),
        ("HOME", "/home/u"),
        ("USERPROFILE", "/profile"),
    ]);
    assert_eq!(codex_home_in(env), PathBuf::from("/opt/codex"));
}

/// PowerShell and cmd leave `HOME` unset. Reading only `HOME` put the block
/// in `.\.codex` under the working directory, which Codex never reads.
#[cfg(windows)]
#[test]
fn on_windows_codex_home_is_in_the_profile_without_home() {
    let env = env_of(&[("USERPROFILE", r"C:\Users\u")]);
    assert_eq!(codex_home_in(env), PathBuf::from(r"C:\Users\u\.codex"));
    let env = env_of(&[("USERPROFILE", r"C:\Users\u"), ("HOME", "")]);
    assert_eq!(codex_home_in(env), PathBuf::from(r"C:\Users\u\.codex"));
}

#[cfg(unix)]
#[test]
fn on_unix_codex_home_is_under_home() {
    let env = env_of(&[("HOME", "/home/u"), ("USERPROFILE", "/elsewhere")]);
    assert_eq!(codex_home_in(env), PathBuf::from("/home/u/.codex"));
}

/// A ChatGPT login is pointed with `-c`, the config file only under a key.
#[test]
fn a_chatgpt_login_gets_a_flag_and_an_api_key_the_file() {
    assert_eq!(
        codex_flags_for(9131, CodexAuth::Subscription),
        Some(vec![
            "-c".to_string(),
            "openai_base_url=\"http://127.0.0.1:9131/v1\"".to_string(),
        ])
    );
    assert_eq!(codex_flags_for(9131, CodexAuth::ApiKey), None);
}

#[test]
fn quoted_and_multiline_assignments_are_overridden_and_restored() {
    for (index, original) in [
        "\"model_provider\" = \"mine\"\n",
        "model_provider = \"\"\"\nmine\"\"\"\n",
        "instructions = \"\"\"\nmodel_provider = example\n[example]\n\"\"\"\nmodel_provider = 'mine'\n",
    ].iter().enumerate() {
        let scratch = Scratch::new(&format!("toml-spans-{index}"));
        scratch.write(original);
        let target = scratch.target(9240);
        let before: toml::Table = toml::from_str(original).unwrap();
        claim(&target).unwrap();
        let during: toml::Table = toml::from_str(&scratch.read()).unwrap();
        assert_eq!(during["model_provider"].as_str(), Some("kompressor"));
        assert_eq!(during.get("instructions"), before.get("instructions"));
        release(&target, false).unwrap();
        assert_eq!(scratch.read(), *original);
    }
}

#[test]
fn a_new_session_restores_the_original_after_a_crashed_session() {
    let scratch = Scratch::new("crashed-reclaim");
    let original = "model_provider = 'mine'\n";
    scratch.write(original);
    let target = scratch.target(9241);
    claim(&target).unwrap();
    let_go(&target.path);
    claim(&target).unwrap();
    release(&target, false).unwrap();
    assert_eq!(scratch.read(), original);
}

#[test]
fn a_new_session_does_not_restore_an_orphaned_proxy_block() {
    let scratch = Scratch::new("orphan-reclaim");
    let original = "model_provider = 'mine'\n";
    scratch.write(original);
    let target = scratch.target(9243);
    claim(&target).unwrap();
    let_go(&target.path);
    std::fs::remove_file(target.owners_path()).unwrap();
    claim(&target).unwrap();
    release(&target, false).unwrap();
    assert_eq!(scratch.read(), original);
    assert!(!scratch.read().contains(BEGIN));
}

#[test]
fn an_invalid_injection_leaves_the_configuration_untouched() {
    // An existing `[model_providers.kompressor]` table is commented out for
    // the session instead (see the `existing-table` case above); a dotted
    // key defining the same table is the shape that still cannot be.
    let scratch = Scratch::new("existing-provider");
    let original = "model_providers.kompressor.name = 'my provider'\n";
    scratch.write(original);
    let target = scratch.target(9242);
    assert!(claim(&target).is_err());
    assert_eq!(scratch.read(), original);
    assert!(!target.owners_path().exists());
}

#[test]
fn cleanup_preserves_edits_to_existing_settings_and_comments() {
    let scratch = Scratch::new("session-edits");
    scratch.write("# original comment\nmodel = \"old\"\n");
    let target = scratch.target(9230);
    claim(&target).unwrap();
    let edited = scratch.read().replace("\"old\"", "\"new\"") + "# added during session\n";
    scratch.write(&edited);
    release(&target, false).unwrap();
    let cleaned = scratch.read();
    assert!(cleaned.contains("model = \"new\""));
    assert!(cleaned.contains("# original comment"));
    assert!(cleaned.contains("# added during session"));
    assert!(!cleaned.contains(BEGIN));
}

#[test]
fn forced_cleanup_preserves_user_settings_in_a_file_we_created() {
    let scratch = Scratch::new("new-session-edits");
    let target = scratch.target(9231);
    claim(&target).unwrap();
    scratch.write(&(scratch.read() + "[projects.example]\ntrust_level = \"trusted\"\n"));
    release(&target, true).unwrap();
    assert!(target.path.exists());
    assert!(scratch.read().contains("[projects.example]"));
    assert!(!scratch.read().contains(BEGIN));
}

#[test]
fn the_injected_block_carries_what_codex_needs_to_reach_the_proxy() {
    let scratch = Scratch::new("inject");
    scratch.write("model = \"gpt-5.5\"\n");
    let target = scratch.target(9123);
    assert_eq!(claim(&target).unwrap(), Claimed::Injected);

    let text = scratch.read();
    assert!(text.contains("openai_base_url = \"http://127.0.0.1:9123/v1\""));
    assert!(text.contains("model_provider = \"kompressor\""));
    assert!(text.contains("[model_providers.kompressor]"));
    // The measured cure for a five-attempt WebSocket handshake.
    assert!(text.contains("supports_websockets = false"));
    // The user's own setting survives.
    assert!(text.contains("model = \"gpt-5.5\""));
}

#[test]
fn the_top_level_keys_precede_every_table() {
    // A bare key after a table header belongs to that table, so getting
    // this wrong would define `model_provider` inside the user's section.
    let scratch = Scratch::new("order");
    scratch.write("[mcp_servers.thing]\ncommand = \"x\"\n");
    let target = scratch.target(9124);
    claim(&target).unwrap();

    let text = scratch.read();
    let key = text.find("model_provider = ").unwrap();
    let table = text.find("[mcp_servers.thing]").unwrap();
    assert!(
        key < table,
        "top-level key must come before any table:\n{text}"
    );
}

#[test]
fn releasing_restores_the_file_byte_for_byte() {
    let scratch = Scratch::new("restore");
    let original = "# my notes\nmodel = \"gpt-5.5\"\n\n[mcp_servers.thing]\ncommand = \"x\"\n";
    scratch.write(original);
    let target = scratch.target(9125);
    claim(&target).unwrap();
    assert_ne!(scratch.read(), original);

    assert_eq!(release(&target, false).unwrap(), Released::Restored);
    assert_eq!(
        scratch.read(),
        original,
        "a comment or a blank line lost here is the user's file damaged"
    );
}

/// Whether every line in `text` ends in CRLF.
fn all_crlf(text: &str) -> bool {
    text.matches('\n').count() == text.matches("\r\n").count()
}

/// A file saved on Windows. Its lines used to come back as LF while the
/// session ran, and for good whenever codex wrote to it meanwhile.
#[test]
fn a_crlf_file_keeps_its_line_endings_through_a_session_codex_edits() {
    let scratch = Scratch::new("crlf");
    let original = "# my notes\r\nopenai_base_url = \"https://example\"\r\nmodel = \"gpt-5.5\"\r\n";
    scratch.write(original);
    let target = scratch.target(9128);
    claim(&target).unwrap();
    let injected = scratch.read();
    assert!(all_crlf(&injected), "{injected:?}");
    assert!(injected.contains(DISABLED));

    // Codex records a trusted project while the session runs.
    scratch.write(&(injected + "\r\n[projects.example]\r\ntrust_level = \"trusted\"\r\n"));
    release(&target, false).unwrap();
    let cleaned = scratch.read();
    assert!(all_crlf(&cleaned), "{cleaned:?}");
    assert!(cleaned.starts_with(original), "{cleaned:?}");
    assert!(cleaned.ends_with("[projects.example]\r\ntrust_level = \"trusted\"\r\n"));
    assert!(!cleaned.contains(BEGIN) && !cleaned.contains(DISABLED));
}

/// Cleaning up without the original to hand (a crashed session, `unwrap`,
/// or a file the user edited mid-session) used to leave the blank line that
/// was put before the foot block, and drop blank lines that opened the file.
#[test]
fn cleanup_without_the_original_adds_and_drops_no_blank_lines() {
    let original =
        "\r\n# my codex config\r\nmodel = \"gpt-5.5\"\r\n\r\n[profiles.x]\r\nmodel = \"o3\"\r\n";

    // Killed mid-session, then `unwrap codex`.
    let scratch = Scratch::new("no-blank-crash");
    scratch.write(original);
    let target = scratch.target(9134);
    claim(&target).unwrap();
    let _ = std::fs::remove_file(target.owners_path());
    assert_eq!(release(&target, true).unwrap(), Released::Restored);
    assert_eq!(scratch.read(), original);
    let_go(&target.path);

    // A line the user appended while the session ran.
    let scratch = Scratch::new("no-blank-edit");
    scratch.write(original);
    let target = scratch.target(9135);
    claim(&target).unwrap();
    scratch.write(&(scratch.read() + "user_added = true\r\n"));
    release(&target, false).unwrap();
    assert_eq!(scratch.read(), format!("{original}user_added = true\r\n"));

    // No final newline: the one line ending added, so the block starts on
    // a line of its own, and nothing else.
    let scratch = Scratch::new("no-final-newline");
    scratch.write("model = \"gpt-5.5\"");
    let target = scratch.target(9136);
    claim(&target).unwrap();
    assert!(scratch.read().contains(&format!("\"gpt-5.5\"\n{BEGIN}")));
    let _ = std::fs::remove_file(target.owners_path());
    release(&target, true).unwrap();
    assert_eq!(scratch.read(), "model = \"gpt-5.5\"\n");
    let_go(&target.path);
}

#[test]
fn unwrap_keeps_a_crlf_file_crlf() {
    let scratch = Scratch::new("crlf-orphan");
    let original = "openai_base_url = \"https://example\"\r\nmodel = \"gpt-5.5\"\r\n";
    scratch.write(original);
    let target = scratch.target(9129);
    claim(&target).unwrap();
    // A session killed without cleaning up leaves no claim behind.
    let _ = std::fs::remove_file(target.owners_path());
    assert_eq!(release(&target, true).unwrap(), Released::Restored);
    let cleaned = scratch.read();
    assert!(all_crlf(&cleaned), "{cleaned:?}");
    assert_eq!(
        cleaned, original,
        "unwrap must leave the file byte for byte"
    );
}

/// A session killed under the file route leaves its block. A later ChatGPT
/// session, pointed by flag, removes it; a block a live session holds stays.
#[test]
fn a_block_left_behind_is_cleared_and_a_held_one_kept() {
    let scratch = Scratch::new("stale");
    let original = "model = \"gpt-5.5\"\n";
    scratch.write(original);
    let target = scratch.target(9132);
    claim(&target).unwrap();
    // Held by this process, which is alive.
    assert_eq!(clear_stale(&target).unwrap(), Released::StillInUse);
    assert!(scratch.read().contains(BEGIN));

    // Killed: its claim never recorded, or recorded and then lost.
    let _ = std::fs::remove_file(target.owners_path());
    assert_eq!(clear_stale(&target).unwrap(), Released::Restored);
    assert_eq!(scratch.read(), original);
    assert_eq!(clear_stale(&target).unwrap(), Released::NotOurs);
    let_go(&target.path);
}

/// An `unwrap` from elsewhere drops this session's claim; the release that
/// follows still takes away its lock file, which nothing else would.
#[test]
fn a_release_after_unwrap_leaves_no_lock_file() {
    let scratch = Scratch::new("unwrapped");
    scratch.write("model = \"gpt-5.5\"\n");
    let target = scratch.target(9133);
    claim(&target).unwrap();
    let held = sibling(
        &target.path,
        &format!(".kompressor-wrap.{}.held", std::process::id()),
    );
    assert!(held.exists());
    let _ = std::fs::remove_file(target.owners_path());
    assert_eq!(release(&target, false).unwrap(), Released::NotOurs);
    assert!(!held.exists());
}

#[test]
fn a_file_we_created_is_removed_rather_than_left_empty() {
    let scratch = Scratch::new("created");
    let target = scratch.target(9126);
    claim(&target).unwrap();
    assert!(target.path.exists());

    release(&target, false).unwrap();
    assert!(
        !target.path.exists(),
        "a config directory we do not own should not keep our leftovers"
    );
}

#[test]
fn claiming_twice_is_idempotent() {
    let scratch = Scratch::new("twice");
    scratch.write("model = \"gpt-5.5\"\n");
    let target = scratch.target(9127);
    claim(&target).unwrap();
    let once = scratch.read();
    assert_eq!(claim(&target).unwrap(), Claimed::AlreadyCurrent);
    assert_eq!(scratch.read(), once, "a second claim must not stack blocks");
}

#[test]
fn a_key_the_user_already_sets_is_commented_out_rather_than_duplicated() {
    // TOML rejects duplicate keys, so appending ours would not win the
    // argument — it would stop Codex reading the file at all. Commenting
    // theirs out is the override TOML does not offer.
    let scratch = Scratch::new("collide");
    scratch.write("model_provider = \"mine\"\n");
    let target = scratch.target(9128);
    claim(&target).expect("a collision is not a reason to give up");

    let written = scratch.read();
    assert!(
        written.contains(&format!("{DISABLED}model_provider = \"mine\"")),
        "the user's line should have been commented, not removed: {written}"
    );
    assert_eq!(
        written
            .lines()
            .filter(|line| assigns(line.trim_start(), "model_provider"))
            .count(),
        1,
        "exactly one live assignment, or the file does not parse: {written}"
    );
}

#[test]
fn the_line_it_commented_out_comes_back_on_release() {
    let scratch = Scratch::new("collide-restore");
    let original = "# my own settings\nmodel_provider = \"mine\"\nmodel = \"gpt-5\"\n";
    scratch.write(original);
    let target = scratch.target(9129);

    claim(&target).unwrap();
    assert!(scratch.read().contains(DISABLED));
    release(&target, false).unwrap();
    assert_eq!(
        scratch.read(),
        original,
        "release must put the file back exactly as it was"
    );
}

#[test]
fn a_line_commented_out_by_a_session_that_died_is_repaired_by_unwrap() {
    // The session is killed before it can clean up, so the sidecar never
    // records a release and the user is left with their own setting
    // commented out by a process that no longer exists. `--unwrap` is the
    // repair, and it has to reach the commented line, not just the block.
    let scratch = Scratch::new("collide-orphan");
    scratch.write("model_provider = \"mine\"\n");
    let target = scratch.target(9130);
    claim(&target).unwrap();
    std::fs::remove_file(target.owners_path()).unwrap();

    release(&target, true).unwrap();
    let repaired = scratch.read();
    assert!(
        !repaired.contains(DISABLED),
        "the user's setting is still commented out: {repaired:?}"
    );
    assert!(
        repaired
            .lines()
            .any(|line| line.trim() == "model_provider = \"mine\""),
        "the user's setting did not come back: {repaired:?}"
    );
    // Whitespace is not asserted: `--unwrap` leaves the blank line that
    // separated the two blocks, which it did before this existed.
}

#[test]
fn claiming_a_file_twice_does_not_comment_the_line_out_twice() {
    let scratch = Scratch::new("collide-twice");
    scratch.write("model_provider = \"mine\"\n");
    let target = scratch.target(9131);
    claim(&target).unwrap();
    let once = scratch.read();
    claim(&target).unwrap();
    assert_eq!(scratch.read(), once, "the second claim changed the file");
    assert_eq!(once.matches(DISABLED).count(), 1);
}

#[test]
fn a_key_of_the_same_name_inside_a_table_is_left_alone() {
    // `openai_base_url` under `[model_providers.x]` is a different key that
    // happens to share a name, and commenting it out would break a provider
    // the user configured for something else entirely.
    let scratch = Scratch::new("collide-table");
    let original = "[model_providers.other]\nmodel_provider = \"theirs\"\n";
    scratch.write(original);
    let target = scratch.target(9132);
    claim(&target).unwrap();
    assert!(
        !scratch.read().contains(DISABLED),
        "a key inside a table is not a collision: {}",
        scratch.read()
    );
}

#[test]
fn the_same_name_inside_a_table_is_not_a_collision() {
    let scratch = Scratch::new("nested");
    scratch.write("[profiles.work]\nmodel_provider = \"mine\"\n");
    let target = scratch.target(9129);
    assert_eq!(claim(&target).unwrap(), Claimed::Injected);
}

#[test]
fn unwrap_strips_a_block_left_by_a_session_that_was_killed() {
    let scratch = Scratch::new("orphan");
    let target = scratch.target(9130);
    claim(&target).unwrap();
    // Lose the ownership record the way a `kill -9` would.
    let _ = std::fs::remove_file(target.owners_path());

    assert_eq!(release(&target, false).unwrap(), Released::NotOurs);
    assert_eq!(release(&target, true).unwrap(), Released::Restored);
    assert!(!scratch.read().contains("kompressor"));
}

#[test]
fn a_marker_without_its_closing_pair_is_left_alone() {
    // Half a block means someone edited the file by hand. Guessing where
    // it ended could delete their content.
    let text = format!("{BEGIN}\nmodel_provider = \"x\"\nkeep = 1\n");
    assert_eq!(strip_blocks(&text), text);
}

#[test]
fn an_api_key_install_gets_the_provider_block_and_its_websocket_setting() {
    let scratch = Scratch::new("keyauth");
    scratch.write("model = \"gpt-5.5\"\n");
    let target = scratch.target(9141);
    claim(&target).unwrap();

    let text = scratch.read();
    assert!(text.contains("model_provider = \"kompressor\""));
    assert!(text.contains("[model_providers.kompressor]"));
    // The only place this can be set; it keeps the session countable.
    assert!(text.contains("supports_websockets = false"));
}

#[test]
fn the_auth_mode_comes_from_codexs_own_auth_file() {
    let scratch = Scratch::new("detect");
    scratch.write_auth("chatgpt");
    assert_eq!(codex_auth(&scratch.0), CodexAuth::Subscription);
    scratch.write_auth("apikey");
    assert_eq!(codex_auth(&scratch.0), CodexAuth::StoredApiKey);
}

/// Each login gets the setting that finds its key.
#[test]
fn the_provider_finds_the_key_where_the_login_keeps_it() {
    let stored = Target::codex_for(9142, Path::new("/x"), CodexAuth::StoredApiKey);
    let env = Target::codex_for(9142, Path::new("/x"), CodexAuth::ApiKey);
    let entry = |target: &Target, key: &str| {
        target.tables[0]
            .entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        entry(&stored, "requires_openai_auth").as_deref(),
        Some("true")
    );
    assert_eq!(entry(&stored, "env_key"), None);
    assert_eq!(
        entry(&env, "env_key").as_deref(),
        Some("\"OPENAI_API_KEY\"")
    );
    assert_eq!(entry(&env, "requires_openai_auth"), None);
}

#[test]
fn an_unreadable_auth_file_is_treated_as_an_api_key() {
    // The mode whose block fails loudly when it is wrong. Guessing
    // subscription instead would route a key-holder past the proxy in
    // silence, which is this command's worst outcome.
    let scratch = Scratch::new("noauth");
    assert_eq!(codex_auth(&scratch.0), CodexAuth::ApiKey);
    std::fs::write(scratch.0.join("auth.json"), "not json at all").unwrap();
    assert_eq!(codex_auth(&scratch.0), CodexAuth::ApiKey);
}

/// Each of these parses before the claim. TOML has no override, so a
/// claim that misses one of them yields a file codex refuses to load.
#[test]
fn a_valid_config_stays_valid_toml_while_claimed_and_comes_back_byte_for_byte() {
    let cases = [
        (
            "quoted-key",
            "\"model_provider\" = \"openai\"\nmodel = \"o3\"\n",
        ),
        (
            "literal-key",
            "'openai_base_url' = 'https://x.example/v1'\n",
        ),
        (
            "multiline-basic",
            "openai_base_url = \"\"\"\nhttps://api.openai.com/v1\"\"\"\nmodel = \"o3\"\n",
        ),
        (
            "multiline-literal",
            "openai_base_url = '''\n[not.a.table]\nhttps://x'''\nmodel = \"o3\"\n",
        ),
        (
            "multiline-array",
            "model_provider = [\n  \"a\",\n  \"b\",\n]\nmodel = \"o3\"\n",
        ),
        (
            "existing-table",
            "model = \"o3\"\n\n[model_providers.kompressor]\nname = \"Existing\"\n\
                 base_url = \"http://localhost:8000/v1\"\n\n[profiles.x]\nmodel = \"o4\"\n",
        ),
        (
            "array-of-tables-first",
            "[[mcp]]\nmodel_provider = \"inside\"\n",
        ),
        (
            "existing-table-spaced",
            "[ model_providers . \"kompressor\" ]\nname = \"Existing\"\n",
        ),
    ];
    for (tag, original) in cases {
        original
            .parse::<toml::Table>()
            .unwrap_or_else(|e| panic!("{tag}: the fixture itself: {e}"));
        let scratch = Scratch::new(&format!("valid-{tag}"));
        scratch.write(original);
        let target = scratch.target(9240);
        claim(&target).unwrap_or_else(|e| panic!("{tag}: {e}"));
        let claimed = scratch.read();
        let parsed = claimed
            .parse::<toml::Table>()
            .unwrap_or_else(|e| panic!("{tag}: claimed file does not parse: {e}\n{claimed}"));
        assert_eq!(
            parsed.get("model_provider").and_then(toml::Value::as_str),
            Some("kompressor"),
            "{tag}"
        );
        assert_eq!(
            parsed["model_providers"]["kompressor"]["base_url"].as_str(),
            Some("http://127.0.0.1:9240/v1"),
            "{tag}"
        );
        release(&target, false).unwrap();
        assert_eq!(scratch.read(), original, "{tag}");
    }
}

/// A shape this textual edit cannot override safely is refused, and the
/// file is left as it was, rather than written in a form codex rejects.
#[test]
fn a_claim_that_would_break_a_valid_file_is_refused() {
    let scratch = Scratch::new("refused");
    let original = "model_providers.kompressor.name = \"dotted\"\n";
    original.parse::<toml::Table>().unwrap();
    scratch.write(original);
    let target = scratch.target(9241);
    let error = claim(&target).expect_err("would not parse");
    assert!(error.to_string().contains("config.toml"), "{error}");
    assert_eq!(scratch.read(), original);
    assert_eq!(release(&target, false).unwrap(), Released::NotOurs);
}
