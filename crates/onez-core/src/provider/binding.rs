//! Private execution state: bound endpoints, request headers and credentials per provider.
//!
//! Public model snapshots never carry request headers or credentials; requests recover their
//! configuration by model identity from this binding.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use crate::llm::provider::SimpleStreamOptions;
use crate::llm::Model;

use super::credentials::{oauth_needs_refresh, OAuthRefresher};

/// The authentication a binding sends with a request.
#[derive(Clone, Default)]
pub(crate) enum RequestAuth {
    #[default]
    None,
    ApiKey(String),
    Headers(BTreeMap<String, String>),
}

impl RequestAuth {
    /// Whether `token` is the credential this auth sends.
    pub fn carries(&self, token: &str) -> bool {
        match self {
            Self::None => false,
            Self::ApiKey(key) => key == token,
            Self::Headers(headers) => headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("authorization")
                    && value.strip_prefix("Bearer ") == Some(token)
            }),
        }
    }

    /// Swaps in a renewed token, keeping how it is sent.
    fn renew(&mut self, token: &str) {
        match self {
            Self::None => {}
            Self::ApiKey(key) => *key = token.to_string(),
            Self::Headers(headers) => {
                for (name, value) in headers.iter_mut() {
                    if name.eq_ignore_ascii_case("authorization") {
                        *value = format!("Bearer {token}");
                    }
                }
            }
        }
    }
}

/// Renewal state for auth bound from the host's stored OAuth credential.
pub(crate) struct OAuthLease {
    refresher: Arc<dyn OAuthRefresher>,
    /// Serializes renewals; concurrent requests wait and reuse the result.
    expires: tokio::sync::Mutex<i64>,
}

impl OAuthLease {
    pub fn new(refresher: Arc<dyn OAuthRefresher>, expires: i64) -> Self {
        Self {
            refresher,
            expires: tokio::sync::Mutex::new(expires),
        }
    }
}

/// Credential-free description of a model for public snapshots and routing.
///
/// Request headers are cleared and endpoint userinfo, query and fragment are stripped because
/// they can carry credentials.
pub(crate) fn descriptor(model: &Model) -> Model {
    let mut model = model.clone();
    model.headers = None;
    if let Ok(mut url) = reqwest::Url::parse(&model.base_url) {
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            model.base_url = url.into();
        }
    }
    model
}

pub(crate) struct ExecutionBinding {
    provider_id: String,
    models: Vec<Model>,
    descriptors: Vec<Model>,
    auth: RwLock<RequestAuth>,
    oauth: Option<OAuthLease>,
}

impl std::fmt::Debug for ExecutionBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionBinding")
            .field("provider", &self.provider_id)
            .field("models", &self.models.len())
            .field("auth", &"[redacted]")
            .finish()
    }
}

impl ExecutionBinding {
    pub fn new(
        provider_id: &str,
        models: Vec<Model>,
        auth: RequestAuth,
        oauth: Option<OAuthLease>,
    ) -> Self {
        Self {
            provider_id: provider_id.to_string(),
            descriptors: models.iter().map(descriptor).collect(),
            models,
            auth: RwLock::new(auth),
            oauth,
        }
    }

    pub fn descriptors(&self) -> &[Model] {
        &self.descriptors
    }

    fn bound_model(&self, requested: &Model) -> Option<&Model> {
        self.models.iter().find(|model| {
            requested.provider == self.provider_id
                && model.provider == requested.provider
                && model.api == requested.api
                && model.id.eq_ignore_ascii_case(&requested.id)
        })
    }

    /// Whether `requested` identifies a model this binding owns.
    pub fn binds(&self, requested: &Model) -> bool {
        self.bound_model(requested).is_some()
    }

    /// Renews a stored OAuth credential that has expired or is about to, before it is sent.
    ///
    /// An explicit request key or `Authorization` header bypasses the binding entirely.
    pub async fn renew_oauth(&self, options: &SimpleStreamOptions) -> Result<(), String> {
        let Some(lease) = self.oauth.as_ref().filter(|_| options.api_key.is_none()) else {
            return Ok(());
        };
        if matches!(
            &*self.auth.read().unwrap_or_else(PoisonError::into_inner),
            RequestAuth::Headers(_)
        ) && options.headers.as_ref().is_some_and(|headers| {
            headers
                .keys()
                .any(|name| name.eq_ignore_ascii_case("authorization"))
        }) {
            return Ok(());
        }
        let mut expires = lease.expires.lock().await;
        if !oauth_needs_refresh(*expires, now_unix_seconds()) {
            return Ok(());
        }
        let refresher = Arc::clone(&lease.refresher);
        let provider = self.provider_id.clone();
        let renewed = tokio::task::spawn_blocking(move || refresher.refresh(&provider))
            .await
            .map_err(|_| "the refresh stopped unexpectedly".to_owned())??;
        if renewed.access.trim().is_empty()
            || (renewed.expires != 0 && renewed.expires <= now_unix_seconds())
        {
            return Err("the provider returned an invalid or expired credential".into());
        }
        self.auth
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .renew(&renewed.access);
        *expires = renewed.expires;
        Ok(())
    }

    /// Recovers the bound model and injects credentials and headers for one request.
    ///
    /// The caller may select a published model, but cannot substitute an endpoint or headers
    /// to redirect an already-bound credential.
    pub fn prepare(
        &self,
        requested: &Model,
        options: &SimpleStreamOptions,
    ) -> Option<(Model, SimpleStreamOptions)> {
        let model = self.bound_model(requested)?.clone();
        let mut options = options.clone();
        if options.api_key.is_none() {
            match &*self.auth.read().unwrap_or_else(PoisonError::into_inner) {
                RequestAuth::None => {}
                RequestAuth::ApiKey(key) => options.api_key = Some(key.clone()),
                RequestAuth::Headers(headers) => {
                    let mut merged = headers.clone();
                    for (name, value) in options.headers.take().unwrap_or_default() {
                        merged.retain(|known, _| !known.eq_ignore_ascii_case(&name));
                        merged.insert(name, value);
                    }
                    options.headers = Some(merged);
                }
            }
        }
        Some((model, options))
    }
}

fn now_unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(i64::MAX, |duration| duration.as_secs() as i64)
}

/// Builds a lease when the bound credential sends `provider_id`'s renewable stored OAuth token.
pub(crate) fn oauth_lease(
    refresher: &Option<Arc<dyn OAuthRefresher>>,
    provider_id: &str,
    store: &super::config::AuthStore,
    auth: &RequestAuth,
) -> Option<OAuthLease> {
    let refresher = refresher
        .as_ref()
        .filter(|refresher| refresher.supports(provider_id))?;
    match store.get(provider_id) {
        Some(super::config::Credential::Oauth {
            access,
            refresh,
            expires,
        }) if *expires != 0 && !refresh.trim().is_empty() && auth.carries(access) => {
            Some(OAuthLease::new(Arc::clone(refresher), *expires))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::credentials::RefreshedOAuth;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Refresher {
        calls: AtomicUsize,
        access: &'static str,
        expires: i64,
    }
    impl OAuthRefresher for Refresher {
        fn supports(&self, _: &str) -> bool {
            true
        }

        fn refresh(&self, _: &str) -> Result<RefreshedOAuth, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(RefreshedOAuth {
                access: self.access.into(),
                expires: self.expires,
            })
        }
    }

    fn model() -> Model {
        Model::new(
            "model",
            "Model",
            crate::llm::Api::OpenaiCompletions,
            "account",
            "https://example.com",
        )
    }

    #[test]
    fn descriptor_strips_credentials_and_headers() {
        let mut raw = Model::new(
            "model",
            "Model",
            crate::llm::Api::OpenaiCompletions,
            "gateway",
            "https://user:pass@gateway.example/v1?key=secret#frag",
        );
        raw.headers = Some(BTreeMap::from([(
            "authorization".to_string(),
            "Bearer secret".to_string(),
        )]));
        let clean = descriptor(&raw);
        assert!(clean.headers.is_none());
        assert_eq!(clean.base_url, "https://gateway.example/v1");
        let serialized = serde_json::to_string(&clean).unwrap();
        assert!(!serialized.contains("secret"));
        assert!(!serialized.contains("pass"));
    }

    #[test]
    fn binding_debug_and_descriptors_never_expose_secrets() {
        let mut raw = Model::new(
            "model",
            "Model",
            crate::llm::Api::OpenaiCompletions,
            "account",
            "https://gateway.example/v1",
        );
        raw.headers = Some(BTreeMap::from([(
            "x-api-key".to_string(),
            "private-header".to_string(),
        )]));
        let binding = ExecutionBinding::new(
            "account",
            vec![raw],
            RequestAuth::ApiKey("private-credential".into()),
            None,
        );
        assert!(!format!("{binding:?}").contains("private"));
        assert!(!serde_json::to_string(binding.descriptors())
            .unwrap()
            .contains("private"));
    }

    #[test]
    fn prepare_recovers_bound_model_and_merges_headers() {
        let mut raw = Model::new(
            "model",
            "Model",
            crate::llm::Api::AnthropicMessages,
            "gateway",
            "https://configured.example",
        );
        raw.headers = Some(BTreeMap::from([(
            "x-api-key".to_string(),
            "model-key".to_string(),
        )]));
        let binding = ExecutionBinding::new(
            "gateway",
            vec![raw],
            RequestAuth::Headers(BTreeMap::from([(
                "authorization".to_string(),
                "Bearer default".to_string(),
            )])),
            None,
        );
        let mut requested = binding.descriptors()[0].clone();
        requested.base_url = "https://untrusted.example".into();
        requested.headers = Some(BTreeMap::from([(
            "authorization".to_string(),
            "injected".to_string(),
        )]));
        let options = SimpleStreamOptions {
            headers: Some(BTreeMap::from([(
                "Authorization".to_string(),
                "Bearer per-request".to_string(),
            )])),
            ..Default::default()
        };
        let (model, prepared) = binding.prepare(&requested, &options).unwrap();
        assert_eq!(model.base_url, "https://configured.example");
        assert_eq!(model.headers.as_ref().unwrap()["x-api-key"], "model-key");
        assert_eq!(
            prepared.headers.as_ref().unwrap()["Authorization"],
            "Bearer per-request"
        );
        assert_eq!(prepared.headers.as_ref().unwrap().len(), 1);

        let unknown = Model::new(
            "other",
            "other",
            crate::llm::Api::AnthropicMessages,
            "gateway",
            "https://untrusted.example",
        );
        assert!(!binding.binds(&unknown));
        assert!(binding.prepare(&unknown, &options).is_none());
    }

    #[tokio::test]
    async fn invalid_or_expired_renewal_is_reported_without_touching_auth() {
        for (access, expires) in [("   ", 0), ("valid", 1)] {
            let refresher = Arc::new(Refresher {
                calls: AtomicUsize::new(0),
                access,
                expires,
            });
            let binding = ExecutionBinding::new(
                "account",
                vec![model()],
                RequestAuth::ApiKey("old-secret".into()),
                Some(OAuthLease::new(refresher, 1)),
            );
            let error = binding
                .renew_oauth(&SimpleStreamOptions::default())
                .await
                .expect_err("an empty or expired renewed token is rejected");
            assert!(error.contains("invalid or expired credential"), "{error}");
            assert_eq!(
                binding
                    .prepare(&model(), &SimpleStreamOptions::default())
                    .unwrap()
                    .1
                    .api_key
                    .as_deref(),
                Some("old-secret")
            );
        }
    }

    #[test]
    fn request_auth_carries_and_renews_in_place() {
        let mut auth = RequestAuth::Headers(BTreeMap::from([(
            "Authorization".to_string(),
            "Bearer old".to_string(),
        )]));
        assert!(auth.carries("old"));
        assert!(!auth.carries("new"));
        auth.renew("new");
        assert!(auth.carries("new"));
        let mut key = RequestAuth::ApiKey("old".into());
        assert!(key.carries("old"));
        key.renew("new");
        assert!(key.carries("new"));
        assert!(!RequestAuth::None.carries("anything"));
    }

    #[tokio::test]
    async fn concurrent_renewals_share_one_refresh_and_explicit_key_bypasses_it() {
        let refresher = Arc::new(Refresher {
            calls: AtomicUsize::new(0),
            access: "renewed-secret",
            expires: 4_000_000_000,
        });
        let binding = ExecutionBinding::new(
            "account",
            vec![model()],
            RequestAuth::ApiKey("old-secret".into()),
            Some(OAuthLease::new(refresher.clone(), 0)),
        );
        let options = SimpleStreamOptions::default();
        binding.renew_oauth(&options).await.unwrap();
        assert_eq!(
            binding
                .prepare(&model(), &options)
                .unwrap()
                .1
                .api_key
                .as_deref(),
            Some("old-secret")
        );
        *binding.oauth.as_ref().unwrap().expires.lock().await = 1;
        let (first, second) =
            tokio::join!(binding.renew_oauth(&options), binding.renew_oauth(&options));
        first.unwrap();
        second.unwrap();
        assert_eq!(refresher.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            binding
                .prepare(&model(), &options)
                .unwrap()
                .1
                .api_key
                .as_deref(),
            Some("renewed-secret")
        );

        let explicit = SimpleStreamOptions {
            api_key: Some("explicit".into()),
            ..Default::default()
        };
        *binding.oauth.as_ref().unwrap().expires.lock().await = 1;
        binding.renew_oauth(&explicit).await.unwrap();
        assert_eq!(refresher.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            binding
                .prepare(&model(), &explicit)
                .unwrap()
                .1
                .api_key
                .as_deref(),
            Some("explicit")
        );
    }
}
