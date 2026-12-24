use super::*;

fn server(name: &str, command: Option<&str>, url: Option<&str>) -> McpServerConfig {
    McpServerConfig {
        name: name.to_string(),
        command: command.map(str::to_string),
        url: url.map(str::to_string),
        ..Default::default()
    }
}

/// The error, since `Upstream` has no `Debug` for `unwrap_err`.
async fn refused(config: McpServerConfig) -> UpstreamError {
    match Upstream::connect(&config).await {
        Ok(upstream) => panic!("{:?} was fronted", upstream.name),
        Err(error) => error,
    }
}

/// What the child's environment is told, name by name: `Some` to set,
/// `None` to remove from what it would inherit.
fn told(config: &McpServerConfig) -> std::collections::BTreeMap<String, Option<String>> {
    spawn_command("server", config)
        .as_std()
        .get_envs()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.map(|value| value.to_string_lossy().into_owned()),
            )
        })
        .collect()
}

/// Our credential is ours: a fronted server does not inherit it.
#[test]
fn a_spawned_server_is_not_handed_our_credentials() {
    let env = told(&server("fs", Some("server"), None));
    for name in [
        "KOMPRESSOR_API_KEY",
        "KOMPRESSOR_SECRET",
        "KOMPRESSOR_TENANT",
    ] {
        assert_eq!(env.get(name), Some(&None), "{name} is removed");
    }
    assert_eq!(env.get(FRONTED_MARKER), Some(&Some("1".to_string())));
    assert_eq!(
        env.len(),
        4,
        "everything else is inherited as it is: {env:?}"
    );
}

/// An entry that names one in its `env` means it: a kompressor fronted on
/// purpose is given the key it is configured with, and still cannot
/// clear the recursion marker.
#[test]
fn a_credential_an_entry_names_is_passed() {
    let mut config = server("inner", Some("kompressor"), None);
    config.args = vec!["mcp".to_string(), "serve".to_string()];
    config.env = [
        ("KOMPRESSOR_API_KEY", "its-own-key"),
        ("FS_ROOT", "/srv"),
        (FRONTED_MARKER, ""),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect();
    let env = told(&config);
    assert_eq!(
        env.get("KOMPRESSOR_API_KEY"),
        Some(&Some("its-own-key".to_string()))
    );
    assert_eq!(env.get("KOMPRESSOR_SECRET"), Some(&None));
    assert_eq!(env.get("FS_ROOT"), Some(&Some("/srv".to_string())));
    assert_eq!(env.get(FRONTED_MARKER), Some(&Some("1".to_string())));
    let command = spawn_command("kompressor", &config);
    let args: Vec<_> = command.as_std().get_args().collect();
    assert_eq!(args, ["mcp", "serve"]);
}

#[tokio::test]
async fn a_blank_name_is_refused() {
    // Whitespace counts as blank: the name is trimmed before it is used.
    for name in ["", "   "] {
        let error = refused(server(name, Some("/bin/true"), None)).await;
        assert!(matches!(error, UpstreamError::Unnamed { .. }), "{error}");
    }
}

#[tokio::test]
async fn a_name_holding_the_separator_is_refused() {
    let error = refused(server("fs__x", Some("/bin/true"), None)).await;
    assert!(matches!(error, UpstreamError::Ambiguous { .. }), "{error}");
}

#[tokio::test]
async fn a_server_that_never_answers_initialize_is_given_up_on() {
    let mut config = server("slow", Some("sleep"), None);
    config.args = vec!["30".to_string()];
    config.startup_timeout = std::time::Duration::from_millis(200);
    let started = std::time::Instant::now();
    let error = refused(config).await;
    assert!(matches!(error, UpstreamError::Timeout { .. }), "{error}");
    assert_eq!(
        error.to_string(),
        r#"mcp server "slow" did not answer initialize within 200ms"#
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "waited {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn neither_command_nor_url_is_refused() {
    let error = refused(server("fs", None, None)).await;
    assert!(
        matches!(error, UpstreamError::Unconfigured { .. }),
        "{error}"
    );
    assert_eq!(
        error.to_string(),
        r#"mcp server "fs" names neither command nor url"#
    );
}

#[tokio::test]
async fn both_command_and_url_is_refused_before_anything_is_spawned() {
    // A command that would fail to start if it were run: refusing on the
    // configuration first means this never gets that far.
    let config = server(
        "fs",
        Some("/nonexistent/mcp-server"),
        Some("http://localhost/mcp"),
    );
    let error = refused(config).await;
    assert!(
        matches!(error, UpstreamError::Overconfigured { .. }),
        "{error}"
    );
}

#[tokio::test]
async fn a_url_is_refused_by_name() {
    let error = refused(server("remote", None, Some("https://example.invalid/mcp"))).await;
    assert!(
        matches!(error, UpstreamError::UrlUnsupported { .. }),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("url is not supported yet; use command"),
        "{error}"
    );
}

#[tokio::test]
async fn a_command_that_cannot_start_names_the_server() {
    let error = refused(server(" fs ", Some("/nonexistent/mcp-server"), None)).await;
    assert!(matches!(error, UpstreamError::Start { .. }), "{error}");
    assert!(
        error
            .to_string()
            .starts_with(r#"could not start mcp server "fs": "#),
        "the trimmed name is the one reported: {error}"
    );
}

#[tokio::test]
async fn a_command_that_is_not_an_mcp_server_fails_to_initialize() {
    // Starts, then exits without answering `initialize`.
    let error = refused(server("fs", Some("/bin/true"), None)).await;
    assert!(matches!(error, UpstreamError::Initialize { .. }), "{error}");
}
