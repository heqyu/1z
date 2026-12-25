//! Provider-scoped credential resolution, readiness reporting and OAuth renewal hooks.

use std::collections::BTreeMap;

use serde::Serialize;

use super::config::{provider_is_openai_codex, AuthStore, Credential, ProviderConfig};
use super::values::{resolve_template, ValueSource};

/// Seconds before expiry at which a stored OAuth credential is renewed, so a token cannot
/// expire between the readiness check and the provider request.
pub const OAUTH_REFRESH_MARGIN_SECS: i64 = 60;

/// Where a resolved credential came from. Safe to expose to the UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum CredentialSource {
    Explicit,
    StoredApiKey,
    StoredOauth,
    ProviderConfig,
    Environment(String),
    Headers,
    Missing,
}

impl CredentialSource {
    pub fn is_present(&self) -> bool {
        !matches!(self, Self::Missing)
    }
}

/// Local readiness only; this does not claim that a server accepted the key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AuthStatus {
    Missing,
    Ready,
    Expired,
}

/// Safe for UI snapshots and change notifications; contains no credential values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AuthState {
    pub status: AuthStatus,
    pub source: CredentialSource,
}

impl AuthState {
    pub fn is_ready(&self) -> bool {
        self.status == AuthStatus::Ready
    }
}

/// Renewed OAuth access token already persisted by the caller.
///
/// Intentionally does not implement `Debug` to avoid leaking secret material.
pub struct RefreshedOAuth {
    pub access: String,
    /// Unix epoch seconds; `0` means the credential does not expire.
    pub expires: i64,
}

/// Host-supplied renewal hook for stored OAuth credentials.
pub trait OAuthRefresher: Send + Sync {
    fn supports(&self, provider: &str) -> bool;
    /// Renew and persist `provider`'s stored credential. The error is shown to the user and
    /// must not contain credential material.
    fn refresh(&self, provider: &str) -> Result<RefreshedOAuth, String>;
}

/// Resolved credential value for one provider request.
///
/// Intentionally does not implement `Debug` to avoid leaking secret material.
pub struct ResolvedCredential {
    pub key: Option<String>,
    pub source: CredentialSource,
    pub bearer: bool,
}

/// Whether a stored OAuth credential expiring at `expires` (Unix seconds, `0` for never)
/// should be renewed before it is used at `now`.
pub fn oauth_needs_refresh(expires: i64, now: i64) -> bool {
    expires != 0 && expires <= now.saturating_add(OAUTH_REFRESH_MARGIN_SECS)
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|key| !key.trim().is_empty())
}

/// Resolves the credential for `provider`, applying the precedence:
/// stored API key, stored OAuth access token, provider-config API key, then the
/// provider-scoped environment fallback. Environment fallbacks never cross provider identities.
pub fn resolve_refreshable(
    provider: &str,
    config: Option<&ProviderConfig>,
    store: &AuthStore,
    values: &dyn ValueSource,
    refreshable: bool,
) -> ResolvedCredential {
    let default_bearer = config
        .and_then(|config| config.auth_header)
        .unwrap_or(false);
    let credential = |key: String, source: CredentialSource, bearer: bool| ResolvedCredential {
        key: Some(key),
        source,
        bearer,
    };
    match store.get(provider) {
        Some(Credential::ApiKey {
            key: Some(raw),
            env,
        }) => {
            if let Some(key) = nonempty(resolve_template(raw, env.as_ref(), values)) {
                return credential(key, CredentialSource::StoredApiKey, default_bearer);
            }
        }
        Some(Credential::Oauth {
            access,
            refresh,
            expires,
        }) if !access.trim().is_empty() => {
            let now = values.now_unix_seconds();
            if *expires == 0 || *expires > now || (refreshable && !refresh.trim().is_empty()) {
                return credential(access.clone(), CredentialSource::StoredOauth, true);
            }
        }
        _ => {}
    }
    if let Some(key) = config
        .and_then(|config| config.api_key.as_deref())
        .and_then(|raw| nonempty(resolve_template(raw, None, values)))
    {
        return credential(key, CredentialSource::ProviderConfig, default_bearer);
    }
    if provider == "anthropic" {
        if let Some(key) = nonempty(values.env("ANTHROPIC_AUTH_TOKEN")) {
            return credential(
                key,
                CredentialSource::Environment("ANTHROPIC_AUTH_TOKEN".into()),
                true,
            );
        }
        if let Some(key) = nonempty(values.env("ANTHROPIC_API_KEY")) {
            return credential(
                key,
                CredentialSource::Environment("ANTHROPIC_API_KEY".into()),
                default_bearer,
            );
        }
    }
    // The Codex subscription provider authenticates only with stored OAuth credentials.
    if provider == "openai" && !config.is_some_and(provider_is_openai_codex) {
        if let Some(key) = nonempty(values.env("OPENAI_API_KEY")) {
            return credential(
                key,
                CredentialSource::Environment("OPENAI_API_KEY".into()),
                default_bearer,
            );
        }
    }
    ResolvedCredential {
        key: None,
        source: CredentialSource::Missing,
        bearer: default_bearer,
    }
}

/// Whether any header carries a credential name with a non-empty value.
pub fn has_header_auth(headers: Option<&BTreeMap<String, String>>) -> bool {
    headers.is_some_and(|headers| {
        headers.iter().any(|(name, value)| {
            ["authorization", "x-api-key", "cf-aig-authorization"]
                .contains(&name.to_ascii_lowercase().as_str())
                && !value.trim().is_empty()
        })
    })
}

/// Local readiness for one provider, using the same credential rules as execution.
///
/// `has_headers` reports whether the provider's expanded request headers carry auth.
pub fn auth_state(
    provider: &str,
    config: Option<&ProviderConfig>,
    store: &AuthStore,
    values: &dyn ValueSource,
    refreshable: bool,
    has_headers: bool,
) -> AuthState {
    let resolved = resolve_refreshable(provider, config, store, values, refreshable);
    if resolved.source.is_present() && resolved.key.is_some() {
        return AuthState {
            status: AuthStatus::Ready,
            source: resolved.source,
        };
    }
    if has_headers {
        return AuthState {
            status: AuthStatus::Ready,
            source: CredentialSource::Headers,
        };
    }
    let expired = matches!(
        store.get(provider),
        Some(Credential::Oauth { expires, .. })
            if *expires != 0 && *expires <= values.now_unix_seconds()
    );
    AuthState {
        status: if expired {
            AuthStatus::Expired
        } else {
            AuthStatus::Missing
        },
        source: CredentialSource::Missing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    fn provider(
        api: Option<&str>,
        api_key: Option<&str>,
        auth_header: Option<bool>,
    ) -> ProviderConfig {
        ProviderConfig {
            name: None,
            base_url: None,
            api_key: api_key.map(str::to_string),
            api: api.map(str::to_string),
            headers: None,
            auth_header,
            models: Vec::new(),
        }
    }

    #[test]
    fn stored_api_key_wins_over_oauth_and_config_and_env() {
        let store = AuthStore::from([(
            "gateway".to_string(),
            Credential::ApiKey {
                key: Some("$KEY".into()),
                env: Some(BTreeMap::from([("KEY".to_string(), "stored".to_string())])),
            },
        )]);
        let config = provider(None, Some("configured"), Some(true));
        let env = values(&[("ANTHROPIC_API_KEY", "env"), ("OPENAI_API_KEY", "env")]);
        let resolved = resolve_refreshable("gateway", Some(&config), &store, &env, false);
        assert_eq!(resolved.key.as_deref(), Some("stored"));
        assert_eq!(resolved.source, CredentialSource::StoredApiKey);
        assert!(resolved.bearer);
    }

    #[test]
    fn oauth_precedes_config_key_and_honors_expiry_and_refresh() {
        struct Clock(i64);
        impl ValueSource for Clock {
            fn env(&self, _: &str) -> Option<String> {
                None
            }
            fn now_unix_seconds(&self) -> i64 {
                self.0
            }
        }
        let store = AuthStore::from([(
            "gateway".to_string(),
            Credential::Oauth {
                access: "access".into(),
                refresh: "refresh".into(),
                expires: 5_000,
            },
        )]);
        let config = provider(None, Some("configured"), None);
        let resolved = resolve_refreshable("gateway", Some(&config), &store, &Clock(1_000), false);
        assert_eq!(resolved.source, CredentialSource::StoredOauth);
        assert!(resolved.bearer);
        assert_eq!(resolved.key.as_deref(), Some("access"));

        // Expired without refreshable: falls through to the provider config key.
        let stale = resolve_refreshable("gateway", Some(&config), &store, &Clock(10_000), false);
        assert_eq!(stale.source, CredentialSource::ProviderConfig);
        assert_eq!(stale.key.as_deref(), Some("configured"));
        // Expired but refreshable: the binding renews it before use.
        let refreshable =
            resolve_refreshable("gateway", Some(&config), &store, &Clock(10_000), true);
        assert_eq!(refreshable.source, CredentialSource::StoredOauth);
        assert_eq!(refreshable.key.as_deref(), Some("access"));
    }

    #[test]
    fn environment_fallback_is_scoped_to_provider_identity() {
        let env = values(&[
            ("ANTHROPIC_AUTH_TOKEN", "auth-token"),
            ("ANTHROPIC_API_KEY", "anthropic-key"),
            ("OPENAI_API_KEY", "openai-key"),
        ]);
        let store = AuthStore::new();

        let token = resolve_refreshable("anthropic", None, &store, &env, false);
        assert_eq!(token.key.as_deref(), Some("auth-token"));
        assert!(token.bearer);
        assert_eq!(
            token.source,
            CredentialSource::Environment("ANTHROPIC_AUTH_TOKEN".into())
        );

        let env = values(&[("ANTHROPIC_API_KEY", "anthropic-key")]);
        let key = resolve_refreshable("anthropic", None, &store, &env, false);
        assert_eq!(key.key.as_deref(), Some("anthropic-key"));
        assert!(!key.bearer);
        assert_eq!(
            key.source,
            CredentialSource::Environment("ANTHROPIC_API_KEY".into())
        );

        let full = values(&[
            ("ANTHROPIC_API_KEY", "anthropic-key"),
            ("OPENAI_API_KEY", "openai-key"),
        ]);
        let custom = resolve_refreshable("gateway", None, &store, &full, false);
        assert_eq!(custom.source, CredentialSource::Missing);
        assert!(custom.key.is_none());

        // Codex never reads OPENAI_API_KEY.
        let codex = provider(Some("openai-codex-responses"), None, None);
        let resolved = resolve_refreshable("openai", Some(&codex), &store, &full, false);
        assert_eq!(resolved.source, CredentialSource::Missing);

        let openai = resolve_refreshable(
            "openai",
            Some(&provider(None, None, None)),
            &store,
            &full,
            false,
        );
        assert_eq!(openai.key.as_deref(), Some("openai-key"));
    }

    #[test]
    fn auth_state_reports_headers_and_expiry() {
        let values = BTreeMap::new();
        let headers = BTreeMap::from([("X-API-KEY".to_string(), "secret".to_string())]);
        assert!(has_header_auth(Some(&headers)));
        let state = auth_state("gateway", None, &AuthStore::new(), &values, false, true);
        assert_eq!(state.status, AuthStatus::Ready);
        assert_eq!(state.source, CredentialSource::Headers);

        let store = AuthStore::from([(
            "gateway".to_string(),
            Credential::Oauth {
                access: "access".into(),
                refresh: String::new(),
                expires: 1,
            },
        )]);
        let state = auth_state("gateway", None, &store, &values, false, false);
        assert_eq!(state.status, AuthStatus::Expired);
        assert_eq!(state.source, CredentialSource::Missing);

        let config = provider(None, Some("configured"), None);
        let state = auth_state(
            "gateway",
            Some(&config),
            &AuthStore::new(),
            &values,
            false,
            false,
        );
        assert_eq!(state.status, AuthStatus::Ready);
        assert_eq!(state.source, CredentialSource::ProviderConfig);
    }

    #[test]
    fn refresh_window_is_sixty_seconds_and_zero_never_refreshes() {
        assert!(!oauth_needs_refresh(0, i64::MAX));
        assert!(!oauth_needs_refresh(1061, 1000));
        assert!(oauth_needs_refresh(1060, 1000));
        assert!(oauth_needs_refresh(999, 1000));
    }
}
