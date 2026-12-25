//! Provider configuration, credential resolution, execution bindings and model selection.

mod binding;
pub mod config;
pub mod credentials;
mod resolve;
pub mod values;

pub use config::{
    model_compat_warnings, provider_is_anthropic_compatible, provider_is_openai_codex,
    provider_is_openai_completions, provider_is_openai_responses, provider_to_models, AuthStore,
    Credential, ModelDefinition, ModelsConfig, ProviderConfig, ANTHROPIC_DEFAULT_BASE_URL,
    OPENAI_CODEX_DEFAULT_BASE_URL, OPENAI_DEFAULT_BASE_URL,
};
pub use credentials::{
    has_header_auth, oauth_needs_refresh, AuthState, AuthStatus, CredentialSource, OAuthRefresher,
    RefreshedOAuth, ResolvedCredential, OAUTH_REFRESH_MARGIN_SECS,
};
pub use resolve::{
    ModelRequest, ProviderRegistry, ResolveError, ResolvedModel, RuntimeConfig, RuntimeSettings,
};
pub use values::ValueSource;
