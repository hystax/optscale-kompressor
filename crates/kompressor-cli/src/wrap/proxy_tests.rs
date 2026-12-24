use super::*;

#[cfg(unix)]
fn mode_of(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// The generated proxy configuration is the user's own, credentials and
/// all. It must not be readable by other users of the machine.
#[cfg(unix)]
#[test]
fn the_generated_proxy_configuration_is_readable_by_its_owner_alone() {
    let (paths, dir) = scratch("private-config");
    let mut config = Config::default();
    config.auth.secret = "cluster-secret-that-must-stay-private".into();
    let path = write_config(&paths, &config, Vec::new(), 8817).unwrap();
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("cluster-secret-that-must-stay-private"),
        "the premise: the secret is in the file"
    );
    assert_eq!(mode_of(&path), 0o600);

    // A file an earlier version left world-readable is tightened on rewrite.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let again = write_config(&paths, &config, Vec::new(), 8817).unwrap();
    assert_eq!(again, path);
    assert_eq!(mode_of(&path), 0o600);
    let _ = std::fs::remove_dir_all(dir);
}

/// A scratch layout per test. No environment is touched, so these run in
/// parallel with everything else in the binary.
fn scratch(tag: &str) -> (Paths, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "kompressor-wrap-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    (Paths::at(&dir), dir)
}

/// Beside the service these come from, every one of them is taken.
#[test]
fn the_generated_proxy_configuration_names_no_listener_of_the_services() {
    let (paths, dir) = scratch("listeners");
    let mut config = Config::default();
    config.server.stats_listen = "127.0.0.1:8818".into();
    config.server.api_listen = "127.0.0.1:8819".into();
    config.server.mcp_listen = "127.0.0.1:8820".into();
    config.server.proxy_listen = "127.0.0.1:8821".into();
    config.proxy.intercept.listen = Some("127.0.0.1:8840".into());
    let path = write_config(&paths, &config, Vec::new(), 8818).unwrap();
    let written: Config = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(written.server.stats_listen, "");
    assert_eq!(written.server.api_listen, "");
    assert_eq!(written.server.mcp_listen, "");
    assert_eq!(written.server.proxy_listen, "");
    assert_eq!(written.proxy.intercept.listen, None);
    let _ = std::fs::remove_dir_all(dir);
}

/// `--mode` and the cleared listeners are in the file, and the proxy reads
/// the environment over it.
#[test]
fn the_proxy_is_not_given_the_settings_already_in_its_file() {
    let mut config = Config::default();
    config.apply_env(&[
        ("KOMPRESSOR_MODE".into(), "lossless".into()),
        (
            "KOMPRESSOR__SERVER__STATS_LISTEN".into(),
            "127.0.0.1:1".into(),
        ),
        ("KOMPRESSOR_SECRET".into(), "s".into()),
        ("KOMPRESSOR_BODY_CAPTURE".into(), "/tmp/x".into()),
    ]);
    assert_eq!(
        settled_variables(&config).collect::<Vec<_>>(),
        ["KOMPRESSOR_MODE", "KOMPRESSOR__SERVER__STATS_LISTEN"]
    );
}

#[test]
fn a_shared_proxys_stores_are_the_ones_it_opened() {
    let (paths, dir) = scratch("stores");
    let mut theirs = Config::default();
    theirs.refs.path = std::env::temp_dir().join("a/refs.db");
    theirs.stats.path = std::env::temp_dir().join("a/stats.db");
    write_config(&paths, &theirs, Vec::new(), 9105).unwrap();

    let mut ours = Config::default();
    assert!(ours.refs.path.is_relative(), "the premise");
    assert!(
        !adopt_stores(&paths, 9105, &mut ours),
        "a file no live session vouches for may be an older proxy's"
    );
    let clients = paths.clients(9105);
    super::super::paths::ensure_dir(&clients).unwrap();
    std::fs::write(clients.join("1"), "1\n").unwrap();
    assert!(adopt_stores(&paths, 9105, &mut ours));
    assert_eq!(ours.refs.path, theirs.refs.path);
    assert_eq!(ours.stats.path, theirs.stats.path);

    let mut here = Config::default();
    anchor_stores(&mut here).unwrap();
    assert!(here.refs.path.is_absolute() && here.stats.path.is_absolute());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_registered_client_does_not_count_itself() {
    let (paths, dir) = scratch("selfcount");
    register_client(&paths, 9101).expect("marker written");
    assert_eq!(
        other_live_clients(&paths, 9101),
        0,
        "this process is the only client, and it is not an *other* client"
    );
    unregister_client(&paths, 9101);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_dead_peers_marker_is_swept_rather_than_believed() {
    let (paths, dir) = scratch("sweep");
    let clients = paths.clients(9102);
    super::super::paths::ensure_dir(&clients).unwrap();
    // What a killed session leaves: its marker, locked by no one.
    std::fs::write(clients.join("1.held"), "").unwrap();
    assert_eq!(
        other_live_clients(&paths, 9102),
        0,
        "a dead marker counts for nothing"
    );
    assert!(
        !clients.join("1.held").exists(),
        "and it is removed, or it would pin the proxy forever"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A marker with no lock, from a session that could not take one or from
/// an older version, goes by its pid. Read as an abandoned lock, it would
/// be removed under a live session, and its proxy stopped with it.
#[test]
fn a_pid_marker_is_judged_by_its_pid_not_reaped() {
    let (paths, dir) = scratch("pid-marker");
    let clients = paths.clients(9104);
    super::super::paths::ensure_dir(&clients).unwrap();
    // pid 1 is running (init on Linux, assumed alive elsewhere), and a
    // marker with no start time is believed until it goes stale.
    std::fs::write(clients.join("1"), "1\n").unwrap();
    assert_eq!(other_live_clients(&paths, 9104), 1);
    assert!(clients.join("1").exists());
    let _ = std::fs::remove_dir_all(dir);
}

/// A process that ignores the stop line, as a wedged proxy would.
fn deaf_child() -> std::process::Child {
    let mut command = if cfg!(windows) {
        let mut ping = std::process::Command::new("ping");
        ping.args(["-n", "30", "127.0.0.1"]);
        ping
    } else {
        let mut sleep = std::process::Command::new("sleep");
        sleep.arg("30");
        sleep
    };
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

/// Once this process is asked to stop, a proxy that will not go is killed
/// on the short timeout: Windows ends a wrap five seconds after a close.
#[tokio::test]
async fn a_hurried_stop_kills_a_deaf_proxy_on_the_short_timeout() {
    let mut child = deaf_child();
    let begun = std::time::Instant::now();
    stop(&mut child, 9105, std::future::ready(())).await;
    assert!(begun.elapsed() < STOP_TIMEOUT, "{:?}", begun.elapsed());
    assert!(child.try_wait().unwrap().is_some(), "and it is gone");
}

#[test]
fn unregistering_is_idempotent() {
    let (paths, dir) = scratch("idempotent");
    register_client(&paths, 9103).unwrap();
    unregister_client(&paths, 9103);
    unregister_client(&paths, 9103); // must not panic on an already-removed marker
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_generated_config_keeps_the_users_own_upstream() {
    let (paths, dir) = scratch("config");
    let mut base = Config::default();
    base.proxy.upstreams.push(Upstream {
        name: "anthropic".into(),
        path_prefix: "/v1/messages".into(),
        base_url: "http://my-own-gateway.internal".into(),
        ..Default::default()
    });
    let path = write_config(
        &paths,
        &base,
        super::super::agents::upstreams_for(&[super::super::agents::Provider::Anthropic]),
        9104,
    )
    .expect("config written");
    let text = std::fs::read_to_string(path).unwrap();
    assert!(
        text.contains("my-own-gateway.internal"),
        "an explicit mount is a decision and must survive"
    );
    assert!(
        !text.contains("api.anthropic.com"),
        "and must not be shadowed by the built-in default"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_generated_config_adds_what_is_missing_longest_prefix_first() {
    let (paths, dir) = scratch("order");
    let path = write_config(
        &paths,
        &Config::default(),
        super::super::agents::upstreams_for(&[
            super::super::agents::Provider::Anthropic,
            super::super::agents::Provider::OpenAi,
        ]),
        9105,
    )
    .expect("config written");
    let text = std::fs::read_to_string(path).unwrap();
    let anthropic = text.find("/v1/messages").expect("anthropic mounted");
    let openai = text.find("api.openai.com").expect("openai mounted");
    assert!(
        anthropic < openai,
        "the narrower prefix has to be matched first"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_free_port_is_found_above_an_occupied_one() {
    let taken = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = taken.local_addr().unwrap().port();
    let found = find_free_port(port).expect("some port is free");
    assert_ne!(found, port, "the occupied port must not be offered");
    assert!(found > port);
}
