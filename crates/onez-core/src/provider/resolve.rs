//! Model catalog construction, model selection and provider execution bindings.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::llm::event_stream::create_assistant_message_event_stream;
use crate::llm::providers::anthropic::AnthropicProvider;
use crate::llm::providers::openai_completions::OpenAiCompletionsProvider;
use crate::llm::providers::openai_responses::OpenAiResponsesProvider;
use crate::llm::types::{AssistantMessage, ErrorReason, StopReason};
use crate::llm::{
    Api, AssistantMessageEvent, AssistantMessageEventStream, Context, Model, Provider,
    SimpleStreamOptions, ThinkingLevel,
};

use super::binding::{descriptor, oauth_lease, ExecutionBinding, OAuthLease, RequestAuth};
use super::config::{
    default_base_url, model_compat_warnings, provider_api, provider_to_models, AuthStore,
    Credential, ModelsConfig,
};
use super::credentials::{
    auth_state, has_header_auth, resolve_refreshable, AuthState, CredentialSource, OAuthRefresher,
    ResolvedCredential,
};
use super::values::{ResolutionValues, ValueSource};

/// Failure to select or bind a runnable model.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("Invalid provider HTTP or proxy configuration")]
    HttpConfiguration,
    #[error("Unsupported protocol {api} for provider {provider:?}")]
    UnsupportedApi { provider: String, api: String },
    #[error("Unknown provider \"{0}\"")]
    UnknownProvider(String),
    #[error("No model matches \"{pattern}\". Available: {available}")]
    NoMatch { pattern: String, available: String },
    #[error("Model \"{pattern}\" is ambiguous across providers: {matches}")]
    AmbiguousModel { pattern: String, matches: String },
    #[error("No credentials configured for provider \"{provider}\"")]
    NoApiKey { provider: String },
}

/// Model defaults supplied by the host.
#[derive(Clone, Default)]
pub struct RuntimeSettings {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub http_idle_timeout_ms: Option<i64>,
}

/// An explicit model selection request.
#[derive(Default)]
pub struct ModelRequest<'a> {
    pub provider: Option<&'a str>,
    pub api: Option<Api>,
    pub model: Option<&'a str>,
    pub thinking: Option<ThinkingLevel>,
}

/// Host-owned provider implementations and the OAuth renewal hook.
#[derive(Default)]
pub struct ProviderRegistry {
    custom_providers: BTreeMap<(String, String), Arc<dyn Provider>>,
    oauth_refresher: Option<Arc<dyn OAuthRefresher>>,
}

impl ProviderRegistry {
    /// Registers a host-owned provider implementation for one wire protocol.
    pub fn register(&mut self, provider: Arc<dyn Provider>, api: Api) {
        let id = provider.id().to_string();
        self.custom_providers
            .insert((id, api.as_str().to_string()), provider);
    }

    /// Installs the renewal hook consulted before sending stored OAuth credentials.
    pub fn set_oauth_refresher(&mut self, refresher: Arc<dyn OAuthRefresher>) {
        self.oauth_refresher = Some(refresher);
    }

    /// Whether `provider_id`'s stored OAuth credential can be renewed.
    pub fn refreshes_oauth(&self, provider_id: &str) -> bool {
        self.oauth_refresher
            .as_ref()
            .is_some_and(|refresher| refresher.supports(provider_id))
    }
}

/// Immutable configuration inputs read from host-owned storage.
#[derive(Clone, Default)]
pub struct RuntimeConfig {
    pub models: ModelsConfig,
    pub credentials: AuthStore,
    pub settings: RuntimeSettings,
}

/// A selected, runnable model bound to its provider.
#[derive(Clone)]
pub struct ResolvedModel {
    pub provider: Arc<dyn Provider>,
    pub model: Model,
    pub thinking_level: ThinkingLevel,
    pub compat_warnings: Vec<String>,
}

impl std::fmt::Debug for ResolvedModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedModel")
            .field("provider", &self.provider.id())
            .field("model", &self.model.id)
            .field("thinking_level", &self.thinking_level)
            .finish()
    }
}

impl RuntimeConfig {
    /// Every configured model in provider declaration order, plus compatibility diagnostics.
    /// Descriptors and diagnostics omit request headers and credential values.
    pub fn catalog(
        &self,
        _registry: &ProviderRegistry,
        values: &dyn ValueSource,
    ) -> (Vec<Model>, Vec<String>) {
        let mut models = Vec::new();
        for (provider_id, cfg) in &self.models.providers {
            if let Some(built) = provider_to_models(provider_id, cfg, values) {
                models.extend(built.iter().map(descriptor));
            }
        }
        (models, model_compat_warnings(&self.models))
    }

    /// Local, provider-scoped readiness using the same rules as execution.
    pub fn auth_status(
        &self,
        provider: &str,
        registry: &ProviderRegistry,
        values: &dyn ValueSource,
    ) -> AuthState {
        let resolution = ResolutionValues::new(values);
        let values: &dyn ValueSource = &resolution;
        let cfg = self.models.providers.get(provider);
        let has_headers = models_have_header_auth(provider, cfg, values);
        auth_state(
            provider,
            cfg,
            &self.credentials,
            values,
            registry.refreshes_oauth(provider),
            has_headers,
        )
    }

    /// Readiness of every provider configured in the catalog or the credential store.
    pub fn auth_states(
        &self,
        registry: &ProviderRegistry,
        values: &dyn ValueSource,
    ) -> BTreeMap<String, AuthState> {
        let resolution = ResolutionValues::new(values);
        let values: &dyn ValueSource = &resolution;
        let ids: BTreeSet<String> = self
            .models
            .providers
            .keys()
            .cloned()
            .chain(self.credentials.keys().cloned())
            .collect();
        ids.into_iter()
            .map(|id| {
                let state = self.auth_status(&id, registry, values);
                (id, state)
            })
            .collect()
    }

    /// Selects and binds a runnable model.
    pub fn resolve(
        &self,
        request: &ModelRequest<'_>,
        registry: &ProviderRegistry,
        values: &dyn ValueSource,
    ) -> Result<ResolvedModel, ResolveError> {
        let resolution = ResolutionValues::new(values);
        let values: &dyn ValueSource = &resolution;
        let compat_warnings = model_compat_warnings(&self.models);

        if let Some(requested) = request.provider {
            if !self.models.providers.contains_key(requested) {
                return Err(ResolveError::UnknownProvider(requested.to_string()));
            }
        }

        let mut candidates: Vec<ProviderCandidate> = Vec::new();
        for (provider_id, cfg) in &self.models.providers {
            if request
                .provider
                .is_some_and(|requested| requested != provider_id)
            {
                continue;
            }
            let Some(api) = provider_api(cfg) else {
                if request.provider == Some(provider_id.as_str()) {
                    return Err(ResolveError::UnsupportedApi {
                        provider: provider_id.clone(),
                        api: cfg.api.clone().unwrap_or_default(),
                    });
                }
                continue;
            };
            if request.api.as_ref().is_some_and(|wanted| *wanted != api) {
                continue;
            }
            let Some(models) = provider_to_models(provider_id, cfg, values) else {
                continue;
            };
            let credential = resolve_refreshable(
                provider_id,
                Some(cfg),
                &self.credentials,
                values,
                registry.refreshes_oauth(provider_id),
            );
            let header_auth = models
                .iter()
                .any(|model| has_header_auth(model.headers.as_ref()));
            let authenticated = credential.key.is_some() || header_auth;
            candidates.push(ProviderCandidate {
                provider_id: provider_id.clone(),
                api,
                models,
                credential,
                header_auth,
                authenticated,
            });
        }

        let available = candidates
            .iter()
            .flat_map(|candidate| candidate.models.iter().map(|model| model.id.as_str()))
            .collect::<Vec<_>>()
            .join(", ");

        let selected = match request.model {
            Some(pattern) => select_pattern(pattern, request.provider, &candidates, &available)?,
            None => select_default(&self.settings, &candidates, &available)?,
        };
        let candidate = candidates
            .into_iter()
            .find(|candidate| candidate.provider_id == selected.provider)
            .expect("selected provider is a candidate");

        let ProviderCandidate {
            provider_id,
            api,
            models,
            credential,
            header_auth,
            ..
        } = candidate;
        if credential.key.is_none() && !header_auth {
            return Err(ResolveError::NoApiKey {
                provider: provider_id,
            });
        }
        let auth = match &credential.key {
            Some(key) if credential.bearer => RequestAuth::Headers(BTreeMap::from([(
                "authorization".to_string(),
                format!("Bearer {key}"),
            )])),
            Some(key) => RequestAuth::ApiKey(key.clone()),
            None => RequestAuth::None,
        };
        let oauth = match self.credentials.get(&provider_id) {
            Some(Credential::Oauth { .. })
                if matches!(credential.source, CredentialSource::StoredOauth) =>
            {
                oauth_lease(
                    &registry.oauth_refresher,
                    &provider_id,
                    &self.credentials,
                    &auth,
                )
            }
            _ => None,
        };

        let provider = build_provider(
            &provider_id,
            &api,
            models,
            auth,
            oauth,
            &self.settings,
            registry,
            values,
        )?;
        let public_model = provider
            .models()
            .iter()
            .find(|model| model.id.eq_ignore_ascii_case(&selected.model.id))
            .cloned()
            .unwrap_or(selected.model);
        Ok(ResolvedModel {
            provider,
            model: public_model,
            thinking_level: request.thinking.unwrap_or(ThinkingLevel::Off),
            compat_warnings,
        })
    }
}

struct ProviderCandidate {
    provider_id: String,
    api: Api,
    models: Vec<Model>,
    credential: ResolvedCredential,
    header_auth: bool,
    authenticated: bool,
}

struct SelectedModel {
    provider: String,
    model: Model,
}

fn models_have_header_auth(
    provider_id: &str,
    cfg: Option<&super::config::ProviderConfig>,
    values: &dyn ValueSource,
) -> bool {
    cfg.and_then(|cfg| provider_to_models(provider_id, cfg, values))
        .is_some_and(|models| {
            models
                .iter()
                .any(|model| has_header_auth(model.headers.as_ref()))
        })
}

fn select_pattern(
    pattern: &str,
    provider: Option<&str>,
    candidates: &[ProviderCandidate],
    available: &str,
) -> Result<SelectedModel, ResolveError> {
    let no_match = || ResolveError::NoMatch {
        pattern: pattern.to_string(),
        available: available.to_string(),
    };
    if let Some(provider_id) = provider {
        return candidates
            .iter()
            .find(|candidate| candidate.provider_id == provider_id)
            .and_then(|candidate| {
                candidate
                    .models
                    .iter()
                    .find(|model| model.id.eq_ignore_ascii_case(pattern))
                    .map(|model| SelectedModel {
                        provider: candidate.provider_id.clone(),
                        model: model.clone(),
                    })
            })
            .ok_or_else(no_match);
    }

    // A `provider/model` prefix splits only when it names the longest configured provider.
    let mut split: Option<(usize, &ProviderCandidate, &str)> = None;
    for candidate in candidates {
        let prefix = format!("{}/", candidate.provider_id);
        if let Some(rest) = pattern.strip_prefix(&prefix) {
            if split.is_none_or(|(length, _, _)| prefix.len() > length) {
                split = Some((prefix.len(), candidate, rest));
            }
        }
    }
    if let Some((_, candidate, model_id)) = split {
        if let Some(model) = candidate
            .models
            .iter()
            .find(|model| model.id.eq_ignore_ascii_case(model_id))
        {
            return Ok(SelectedModel {
                provider: candidate.provider_id.clone(),
                model: model.clone(),
            });
        }
    }

    // The complete pattern may itself be the model id (for example an OpenRouter-style
    // `anthropic/claude-sonnet-4.5`).
    let matches: Vec<(&ProviderCandidate, &Model)> = candidates
        .iter()
        .flat_map(|candidate| {
            candidate
                .models
                .iter()
                .filter(|model| model.id.eq_ignore_ascii_case(pattern))
                .map(move |model| (candidate, model))
        })
        .collect();
    choose_matches(pattern, &matches, available)
}

fn choose_matches(
    pattern: &str,
    matches: &[(&ProviderCandidate, &Model)],
    available: &str,
) -> Result<SelectedModel, ResolveError> {
    match matches {
        [] => Err(ResolveError::NoMatch {
            pattern: pattern.to_string(),
            available: available.to_string(),
        }),
        [(candidate, model)] => Ok(SelectedModel {
            provider: candidate.provider_id.clone(),
            model: (*model).clone(),
        }),
        _ => {
            let authenticated: Vec<&(&ProviderCandidate, &Model)> = matches
                .iter()
                .filter(|(candidate, _)| candidate.authenticated)
                .collect();
            if let [only] = authenticated.as_slice() {
                return Ok(SelectedModel {
                    provider: only.0.provider_id.clone(),
                    model: only.1.clone(),
                });
            }
            let mut names: Vec<String> = matches
                .iter()
                .map(|(candidate, model)| format!("{}/{}", candidate.provider_id, model.id))
                .collect();
            names.sort();
            Err(ResolveError::AmbiguousModel {
                pattern: pattern.to_string(),
                matches: names.join(", "),
            })
        }
    }
}

fn select_default(
    settings: &RuntimeSettings,
    candidates: &[ProviderCandidate],
    available: &str,
) -> Result<SelectedModel, ResolveError> {
    if let Some(default_model) = settings.default_model.as_deref() {
        let found = candidates
            .iter()
            .filter(|candidate| {
                settings
                    .default_provider
                    .as_deref()
                    .is_none_or(|wanted| wanted == candidate.provider_id)
            })
            .find(|candidate| candidate.authenticated)
            .and_then(|candidate| {
                candidate
                    .models
                    .iter()
                    .find(|model| model.id.eq_ignore_ascii_case(default_model))
                    .map(|model| SelectedModel {
                        provider: candidate.provider_id.clone(),
                        model: model.clone(),
                    })
            });
        if let Some(selected) = found {
            return Ok(selected);
        }
    }
    for candidate in candidates {
        if candidate.authenticated {
            if let Some(model) = candidate.models.first() {
                return Ok(SelectedModel {
                    provider: candidate.provider_id.clone(),
                    model: model.clone(),
                });
            }
        }
    }
    if let Some(candidate) = candidates
        .iter()
        .find(|candidate| !candidate.models.is_empty())
    {
        return Err(ResolveError::NoApiKey {
            provider: candidate.provider_id.clone(),
        });
    }
    Err(ResolveError::NoMatch {
        pattern: settings
            .default_provider
            .clone()
            .unwrap_or_else(|| "default".to_string()),
        available: available.to_string(),
    })
}

/// Builds the HTTP client used by every provider of one binding.
fn build_http_client(
    models: &[Model],
    api: &Api,
    settings: &RuntimeSettings,
    values: &dyn ValueSource,
) -> Result<reqwest::Client, ResolveError> {
    // Explicit entries prevent proxy lookup from falling back to process env. Disable
    // reqwest's own implicit system proxy discovery as well.
    let env: std::collections::HashMap<String, String> =
        ["http_proxy", "https_proxy", "all_proxy", "no_proxy"]
            .into_iter()
            .map(|name| {
                let value = values
                    .env(name)
                    .or_else(|| values.env(&name.to_ascii_uppercase()))
                    .unwrap_or_default();
                (name.to_string(), value)
            })
            .collect();
    let builder = reqwest::Client::builder().no_proxy();
    let bypass_all = env["no_proxy"]
        .split([',', ' ', '\t', '\n'])
        .any(|host| host == "*");
    if !bypass_all {
        let mut policy = env.clone();
        policy.insert("no_proxy".into(), String::new());
        for target in [
            "http://proxy-validation.invalid",
            "https://proxy-validation.invalid",
        ] {
            crate::llm::http::resolve_http_proxy_url_for_target(target, Some(&policy))
                .map_err(|_| ResolveError::HttpConfiguration)?;
        }
    }
    let fallback = default_base_url(api);
    if models.is_empty() {
        crate::llm::http::resolve_http_proxy_url_for_target(fallback, Some(&env))
            .map_err(|_| ResolveError::HttpConfiguration)?;
    }
    for model in models {
        let target = if model.base_url.is_empty() {
            fallback
        } else {
            model.base_url.as_str()
        };
        crate::llm::http::resolve_http_proxy_url_for_target(target, Some(&env))
            .map_err(|_| ResolveError::HttpConfiguration)?;
    }
    let mut builder = builder.proxy(reqwest::Proxy::custom(move |url| {
        crate::llm::http::resolve_http_proxy_url_for_target(url.as_str(), Some(&env))
            .ok()
            .flatten()
    }));
    let timeout = settings
        .http_idle_timeout_ms
        .unwrap_or(crate::llm::http::DEFAULT_HTTP_IDLE_TIMEOUT_MS);
    builder = builder.pool_idle_timeout(if timeout > 0 {
        Some(std::time::Duration::from_millis(timeout as u64))
    } else {
        None
    });
    builder.build().map_err(|_| ResolveError::HttpConfiguration)
}

#[allow(clippy::too_many_arguments)]
fn build_provider(
    provider_id: &str,
    api: &Api,
    models: Vec<Model>,
    auth: RequestAuth,
    oauth: Option<OAuthLease>,
    settings: &RuntimeSettings,
    registry: &ProviderRegistry,
    values: &dyn ValueSource,
) -> Result<Arc<dyn Provider>, ResolveError> {
    let binding = Arc::new(ExecutionBinding::new(provider_id, models, auth, oauth));
    let inner: Arc<dyn Provider> =
        if let Some(custom) = registry
            .custom_providers
            .get(&(provider_id.to_string(), api.as_str().to_string()))
        {
            custom.clone()
        } else {
            let descriptors = binding.descriptors().to_vec();
            let http = build_http_client(&descriptors, api, settings, values)?;
            match api {
                Api::AnthropicMessages => Arc::new(
                    AnthropicProvider::with_models_without_env_api_key(None, http, descriptors),
                ),
                Api::OpenaiCompletions => {
                    Arc::new(OpenAiCompletionsProvider::with_models_without_env_api_key(
                        provider_id,
                        None,
                        http,
                        descriptors,
                    ))
                }
                Api::OpenaiResponses | Api::OpenaiCodexResponses => {
                    Arc::new(OpenAiResponsesProvider::with_models_without_env_api_key(
                        provider_id,
                        None,
                        http,
                        descriptors,
                    ))
                }
                other => {
                    return Err(ResolveError::UnsupportedApi {
                        provider: provider_id.to_string(),
                        api: other.as_str().to_string(),
                    });
                }
            }
        };
    Ok(Arc::new(ConfiguredProvider {
        id: provider_id.to_string(),
        inner,
        binding,
    }))
}

struct ConfiguredProvider {
    id: String,
    inner: Arc<dyn Provider>,
    binding: Arc<ExecutionBinding>,
}

#[async_trait::async_trait]
impl Provider for ConfiguredProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn models(&self) -> &[Model] {
        self.binding.descriptors()
    }

    async fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: &SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        if !self.binding.binds(model) {
            return unbound_model_error(model, &self.id).await;
        }
        if let Err(error) = self.binding.renew_oauth(options).await {
            let message = format!(
                "服务商 \"{}\" 的 OAuth 登录已过期且刷新失败：{error}。请重新登录。",
                self.id
            );
            return error_stream(model, &self.id, message).await;
        }
        let Some((model, options)) = self.binding.prepare(model, options) else {
            return unbound_model_error(model, &self.id).await;
        };
        self.inner.stream_simple(&model, context, &options).await
    }
}

async fn unbound_model_error(model: &Model, provider_id: &str) -> AssistantMessageEventStream {
    error_stream(
        model,
        provider_id,
        "model is not registered in this provider execution binding".into(),
    )
    .await
}

async fn error_stream(
    model: &Model,
    provider_id: &str,
    message: String,
) -> AssistantMessageEventStream {
    let (mut producer, stream) = create_assistant_message_event_stream();
    producer
        .push(AssistantMessageEvent::Error {
            reason: ErrorReason::Error,
            error: AssistantMessage::terminal(
                model.api.clone(),
                provider_id,
                model.id.clone(),
                StopReason::Error,
                message,
                0,
            ),
        })
        .await;
    stream
}
