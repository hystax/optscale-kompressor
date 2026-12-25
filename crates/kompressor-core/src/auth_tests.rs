use super::*;
use crate::config::ApiKey;

fn keyed() -> Authenticator {
    Authenticator::new(AuthConfig {
        mode: AuthMode::ApiKeys,
        secret: "cluster-secret".into(),
        keys: vec![
            ApiKey {
                key: "sk-alpha".into(),
                tenant: "team-a".into(),
                enabled: true,
                mode: Some(Mode::Aggressive),
            },
            ApiKey {
                key: "sk-retired".into(),
                tenant: "team-b".into(),
                enabled: false,
                mode: None,
            },
        ],
    })
}

#[test]
fn without_auth_every_caller_is_one_anonymous_tenant() {
    let auth = Authenticator::new(AuthConfig::default());
    let identity = auth.resolve(&Credentials::default()).unwrap();
    assert_eq!(identity.tenant, Tenant::anonymous());
    assert!(!identity.trusted);
}

#[test]
fn a_key_resolves_to_its_tenant_and_mode() {
    let identity = keyed()
        .resolve(&Credentials {
            bearer: Some("sk-alpha"),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(identity.tenant.as_str(), "team-a");
    assert_eq!(identity.mode, Some(Mode::Aggressive));
}

#[test]
fn the_anthropic_style_header_is_accepted_too() {
    // reading only the bearer form meant a client authenticating the way the
    // Anthropic SDK does presented nothing we recognised, and its traffic was
    // silently never compressed
    let identity = keyed()
        .resolve(&Credentials {
            api_key: Some("sk-alpha"),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(identity.tenant.as_str(), "team-a");
}

/// A provider credential must not mask our own.
///
/// This is what `X-Kompressor-Key` is *for*: authenticate to this proxy
/// while a different credential goes to the provider. The resolver used to
/// try one candidate, the bearer, so this combination resolved to
/// `Unknown` and the proxy fell open to the anonymous tenant. Two
/// authenticated tenants doing that share one fragment namespace, and
/// handles are content digests rather than access tokens — so a handle
/// from one tenant retrieved under another returned its content.
#[test]
fn a_provider_bearer_does_not_mask_our_own_key() {
    let identity = keyed()
        .resolve(&Credentials {
            bearer: Some("sk-the-providers-own-key"),
            kompressor_key: Some("sk-alpha"),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(identity.tenant.as_str(), "team-a");
}

/// And the same the other way round, for a client that sends its provider
/// credential in the Anthropic-style header.
#[test]
fn a_provider_api_key_header_does_not_mask_our_own_key() {
    let identity = keyed()
        .resolve(&Credentials {
            api_key: Some("sk-the-providers-own-key"),
            kompressor_key: Some("sk-alpha"),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(identity.tenant.as_str(), "team-a");
}

/// Two tenants, each presenting its own key alongside its own provider
/// credential, must not collapse into one namespace.
#[test]
fn two_tenants_behind_provider_credentials_stay_apart() {
    // Its own fixture: `keyed()`'s second key is deliberately disabled, and
    // this needs two live tenants.
    let auth = Authenticator::new(AuthConfig {
        mode: AuthMode::ApiKeys,
        secret: String::new(),
        keys: vec![
            ApiKey {
                key: "sk-alpha".into(),
                tenant: "team-a".into(),
                enabled: true,
                mode: None,
            },
            ApiKey {
                key: "sk-beta".into(),
                tenant: "team-b".into(),
                enabled: true,
                mode: None,
            },
        ],
    });
    let a = auth
        .resolve(&Credentials {
            bearer: Some("provider-a"),
            kompressor_key: Some("sk-alpha"),
            ..Default::default()
        })
        .unwrap();
    let b = auth
        .resolve(&Credentials {
            bearer: Some("provider-b"),
            kompressor_key: Some("sk-beta"),
            ..Default::default()
        })
        .unwrap();
    assert_ne!(a.tenant.as_str(), b.tenant.as_str());
    assert_ne!(a.tenant.as_str(), Tenant::anonymous().as_str());
}

#[test]
fn an_unknown_or_disabled_key_is_refused() {
    let auth = keyed();
    assert_eq!(
        auth.resolve(&Credentials {
            bearer: Some("sk-nope"),
            ..Default::default()
        }),
        Err(AuthError::Unknown)
    );
    assert_eq!(
        auth.resolve(&Credentials {
            bearer: Some("sk-retired"),
            ..Default::default()
        }),
        Err(AuthError::Disabled)
    );
    assert_eq!(
        auth.resolve(&Credentials::default()),
        Err(AuthError::Missing)
    );
}

#[test]
fn only_the_shared_secret_may_name_a_tenant() {
    let auth = keyed();
    // a key holder cannot reach another tenant by asking
    let identity = auth
        .resolve(&Credentials {
            bearer: Some("sk-alpha"),
            requested_tenant: Some("team-b"),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(identity.tenant.as_str(), "team-a");

    let trusted = auth
        .resolve(&Credentials {
            secret: Some("cluster-secret"),
            requested_tenant: Some("team-b"),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(trusted.tenant.as_str(), "team-b");
    assert!(trusted.trusted);
}

#[test]
fn a_wrong_secret_is_refused_rather_than_falling_back_to_a_key() {
    assert_eq!(
        keyed().resolve(&Credentials {
            secret: Some("guessed"),
            bearer: Some("sk-alpha"),
            ..Default::default()
        }),
        Err(AuthError::Unknown)
    );
}

#[test]
fn credential_comparison_does_not_short_circuit() {
    assert!(constant_time_eq("abc", "abc"));
    assert!(!constant_time_eq("abc", "abd"));
    assert!(!constant_time_eq("abc", "abcd"));
    assert!(!constant_time_eq("", "a"));
    assert!(constant_time_eq("", ""));
    // Lengths a multiple of 256 apart, the longer padded with NULs: the
    // length difference used to be truncated to its low byte and vanish.
    for extra in [256, 512, 65_536] {
        let padded = format!("k{}", "\0".repeat(extra));
        assert!(!constant_time_eq("k", &padded), "{extra} NULs");
        assert!(!constant_time_eq(&padded, "k"), "{extra} NULs, reversed");
    }
    assert!(!constant_time_eq("", &"\0".repeat(256)));
}
