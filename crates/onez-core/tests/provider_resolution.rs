//! Provider module integration tests: model resolution, catalog descriptors and bindings.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use indexmap::IndexMap;
use onez_core::llm::event_stream::create_assistant_message_event_stream;
use onez_core::llm::types::{AssistantMessage, ErrorReason, StopReason};
use onez_core::llm::{
    Api, AssistantMessageEvent, AssistantMessageEventStream, Context, Model, Provider,
    SimpleStreamOptions,
};

use onez_core::provider::config::{ModelDefinition, ProviderConfig};
use onez_core::provider::credentials::{AuthStatus, CredentialSource};
use onez_core::provider::{
    AuthStore, Credential, ModelRequest, ModelsConfig, ProviderRegistry, ResolveError,
    RuntimeConfig, RuntimeSettings,
};

fn model_def(id: &str) -> ModelDefinition {
    ModelDefinition {
        id: id.to_string(),
        name: None,
        base_url: None,
        reasoning: None,
        thinking_level_map: None,
        supported_thinking_levels: None,
        context_window: None,
        max_tokens: None,
        cost: None,
        input: None,
        headers: None,
        compat: None,
    }
}

fn provider_cfg(api: &str, base_url: &str, models: &[&str]) -> ProviderConfig {
    ProviderConfig {
        name: None,
        base_url: Some(base_url.to_string()),
        api_key: Some("sk-test".into()),
        api: Some(api.to_string()),
        headers: None,
        auth_header: None,
        models: models.iter().map(|id| model_def(id)).collect(),
    }
}

fn runtime(providers: Vec<(&str, ProviderConfig)>) -> RuntimeConfig {
    let mut map = IndexMap::new();
    for (id, cfg) in providers {
        map.insert(id.to_string(), cfg);
    }
    RuntimeConfig {
        models: ModelsConfig { providers: map },
        credentials: AuthStore::new(),
        settings: RuntimeSettings::default(),
    }
}

fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

#[test]
fn resolves_provider_prefixed_router_model_ids_and_case_insensitive_ids() {
    let config = runtime(vec![(
        "openrouter",
        provider_cfg(
            "openai-completions",
            "https://openrouter.example/v1",
            &["anthropic/claude-sonnet-4.5", "openai/gpt-5"],
        ),
    )]);
    let registry = ProviderRegistry::default();
    let values = env(&[]);
    let resolved = config
        .resolve(
            &ModelRequest {
                model: Some("openrouter/anthropic/claude-sonnet-4.5"),
                ..Default::default()
            },
            &registry,
            &values,
        )
        .unwrap();
    assert_eq!(resolved.model.provider, "openrouter");
    assert_eq!(resolved.model.id, "anthropic/claude-sonnet-4.5");

    let resolved = config
        .resolve(
            &ModelRequest {
                model: Some("ANTHROPIC/CLAUDE-SONNET-4.5"),
                ..Default::default()
            },
            &registry,
            &values,
        )
        .unwrap();
    assert_eq!(resolved.model.id, "anthropic/claude-sonnet-4.5");

    let resolved = config
        .resolve(
            &ModelRequest {
                provider: Some("openrouter"),
                model: Some("OPENAI/GPT-5"),
                ..Default::default()
            },
            &registry,
            &values,
        )
        .unwrap();
    assert_eq!(resolved.model.id, "openai/gpt-5");
}

#[test]
fn ambiguous_model_requires_a_single_authenticated_provider() {
    let mut config = runtime(vec![
        (
            "alpha",
            provider_cfg(
                "openai-completions",
                "https://alpha.example/v1",
                &["shared"],
            ),
        ),
        (
            "beta",
            provider_cfg("openai-completions", "https://beta.example/v1", &["shared"]),
        ),
    ]);
    let registry = ProviderRegistry::default();
    let values = env(&[]);
    let error = config
        .resolve(
            &ModelRequest {
                model: Some("shared"),
                ..Default::default()
            },
            &registry,
            &values,
        )
        .unwrap_err();
    assert!(
        matches!(error, ResolveError::AmbiguousModel { .. }),
        "{error:?}"
    );

    config.credentials.insert(
        "beta".into(),
        Credential::ApiKey {
            key: Some("sk-beta".into()),
            env: None,
        },
    );
    config.models.providers["alpha"].api_key = None;
    let resolved = config
        .resolve(
            &ModelRequest {
                model: Some("shared"),
                ..Default::default()
            },
            &registry,
            &values,
        )
        .unwrap();
    assert_eq!(resolved.model.provider, "beta");
}

#[test]
fn default_selection_prefers_saved_default_then_first_authenticated_provider() {
    let mut config = runtime(vec![
        (
            "alpha",
            provider_cfg(
                "openai-completions",
                "https://alpha.example/v1",
                &["a1", "a2"],
            ),
        ),
        (
            "beta",
            provider_cfg("openai-completions", "https://beta.example/v1", &["b1"]),
        ),
    ]);
    config.models.providers["alpha"].api_key = None;
    config.settings.default_provider = Some("beta".into());
    config.settings.default_model = Some("b1".into());
    let registry = ProviderRegistry::default();
    let values = env(&[]);

    let resolved = config
        .resolve(&ModelRequest::default(), &registry, &values)
        .unwrap();
    assert_eq!(resolved.model.provider, "beta");
    assert_eq!(resolved.model.id, "b1");

    config.models.providers["alpha"].api_key = Some("sk-alpha".into());
    config.settings.default_provider = Some("alpha".into());
    config.settings.default_model = Some("a2".into());
    let resolved = config
        .resolve(&ModelRequest::default(), &registry, &values)
        .unwrap();
    assert_eq!(resolved.model.provider, "alpha");
    assert_eq!(resolved.model.id, "a2");

    config.settings = RuntimeSettings::default();
    config.models.providers["alpha"].api_key = None;
    config.models.providers["beta"].api_key = None;
    let error = config
        .resolve(&ModelRequest::default(), &registry, &values)
        .unwrap_err();
    assert!(matches!(error, ResolveError::NoApiKey { .. }), "{error:?}");
}

#[test]
fn reports_unknown_provider_unsupported_api_and_no_match() {
    let mut config = runtime(vec![(
        "gateway",
        provider_cfg("openai-completions", "https://gateway.example/v1", &["m1"]),
    )]);
    let registry = ProviderRegistry::default();
    let values = env(&[]);
    let unknown = config
        .resolve(
            &ModelRequest {
                provider: Some("missing"),
                ..Default::default()
            },
            &registry,
            &values,
        )
        .unwrap_err();
    assert!(matches!(unknown, ResolveError::UnknownProvider(_)));

    let no_match = config
        .resolve(
            &ModelRequest {
                model: Some("nope"),
                ..Default::default()
            },
            &registry,
            &values,
        )
        .unwrap_err();
    assert!(matches!(no_match, ResolveError::NoMatch { .. }));

    config.models.providers["gateway"].api = Some("mystery".into());
    let unsupported = config
        .resolve(
            &ModelRequest {
                provider: Some("gateway"),
                ..Default::default()
            },
            &registry,
            &values,
        )
        .unwrap_err();
    assert!(matches!(unsupported, ResolveError::UnsupportedApi { .. }));
}

#[test]
fn invalid_proxy_reports_configuration_error_without_leaking_url() {
    let config = runtime(vec![(
        "gateway",
        provider_cfg("openai-completions", "https://gateway.example/v1", &["m1"]),
    )]);
    let registry = ProviderRegistry::default();
    let values = env(&[(
        "https_proxy",
        "socks5://user:secret-proxy@proxy.example:1080",
    )]);
    let error = config
        .resolve(&ModelRequest::default(), &registry, &values)
        .unwrap_err();
    assert!(
        matches!(error, ResolveError::HttpConfiguration),
        "{error:?}"
    );
    let text = error.to_string();
    assert!(!text.contains("secret-proxy"));
    assert!(!text.contains("proxy.example"));
}

#[test]
fn catalog_and_auth_states_omit_headers_and_list_catalog_and_store_providers() {
    let mut config = runtime(vec![(
        "gateway",
        ProviderConfig {
            name: None,
            base_url: Some("https://user:pass@gateway.example/v1?token=abc".into()),
            api_key: Some("sk-gateway".into()),
            api: Some("openai-completions".into()),
            headers: Some(BTreeMap::from([(
                "authorization".to_string(),
                "Bearer header-secret".to_string(),
            )])),
            auth_header: None,
            models: vec![model_def("m1")],
        },
    )]);
    config.credentials.insert(
        "stored-only".into(),
        Credential::ApiKey {
            key: Some("sk-stored".into()),
            env: None,
        },
    );
    let registry = ProviderRegistry::default();
    let values = env(&[]);
    let (catalog, warnings) = config.catalog(&registry, &values);
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].base_url, "https://gateway.example/v1");
    assert!(catalog[0].headers.is_none());
    assert!(warnings.is_empty());
    let serialized = serde_json::to_string(&catalog).unwrap();
    assert!(!serialized.contains("secret") && !serialized.contains("abc"));

    let states = config.auth_states(&registry, &values);
    assert_eq!(states["gateway"].status, AuthStatus::Ready);
    assert_eq!(states["stored-only"].status, AuthStatus::Ready);
    assert_eq!(states["stored-only"].source, CredentialSource::StoredApiKey);
}

#[tokio::test]
async fn unbound_models_are_rejected_before_reaching_the_provider() {
    let config = runtime(vec![(
        "gateway",
        provider_cfg("openai-completions", "https://gateway.example/v1", &["m1"]),
    )]);
    let registry = ProviderRegistry::default();
    let resolved = config
        .resolve(&ModelRequest::default(), &registry, &env(&[]))
        .unwrap();
    let provider_models = resolved.provider.models().to_vec();
    assert_eq!(provider_models.len(), 1);
    assert!(provider_models[0].headers.is_none());

    let unknown = Model::new(
        "other",
        "other",
        Api::OpenaiCompletions,
        "gateway",
        "https://untrusted.example",
    );
    let stream = resolved
        .provider
        .stream_simple(
            &unknown,
            &Context::new(vec![]),
            &SimpleStreamOptions::default(),
        )
        .await;
    let message = stream.result().await.unwrap();
    assert_eq!(message.stop_reason, StopReason::Error);
    assert!(message
        .error_message
        .as_deref()
        .is_some_and(|text| text.contains("not registered")));
}

#[tokio::test]
async fn custom_registered_provider_handles_its_wire_api() {
    struct RecordingProvider {
        id: String,
        models: Vec<Model>,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Provider for RecordingProvider {
        fn id(&self) -> &str {
            &self.id
        }

        fn models(&self) -> &[Model] {
            &self.models
        }

        async fn stream_simple(
            &self,
            _model: &Model,
            _ctx: &Context,
            _opts: &SimpleStreamOptions,
        ) -> AssistantMessageEventStream {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let (mut producer, stream) = create_assistant_message_event_stream();
            producer
                .push(AssistantMessageEvent::Error {
                    reason: ErrorReason::Error,
                    error: AssistantMessage::terminal(
                        Api::OpenaiCompletions,
                        "custom",
                        "m1",
                        StopReason::Error,
                        "recorded",
                        0,
                    ),
                })
                .await;
            stream
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let models = vec![Model::new(
        "m1",
        "m1",
        Api::OpenaiCompletions,
        "custom",
        "https://custom.example/v1",
    )];
    let mut registry = ProviderRegistry::default();
    registry.register(
        Arc::new(RecordingProvider {
            id: "custom".into(),
            models,
            calls: calls.clone(),
        }),
        Api::OpenaiCompletions,
    );
    let config = runtime(vec![(
        "custom",
        provider_cfg("openai-completions", "https://custom.example/v1", &["m1"]),
    )]);
    let resolved = config
        .resolve(&ModelRequest::default(), &registry, &env(&[]))
        .unwrap();
    let stream = resolved
        .provider
        .stream_simple(
            &resolved.model,
            &Context::new(vec![]),
            &SimpleStreamOptions::default(),
        )
        .await;
    let message = stream.result().await.unwrap();
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
