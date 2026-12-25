//! Provider and model configuration types, protocol classification and model catalog entries.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use crate::llm::model::{
    AnthropicMessagesCompat, OpenaiCompletionsCompat, OpenaiResponsesCompat,
    StreamingProtocolCompat,
};
use crate::llm::{Api, InputModality, Model, ModelCost, ThinkingLevel, ThinkingLevelMap};
use serde::{Deserialize, Serialize};

use super::values::{resolve_headers, ValueSource};

pub const ANTHROPIC_DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub const OPENAI_DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
pub const OPENAI_CODEX_DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

/// Provider-scoped credential persisted in the app auth store.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Credential {
    ApiKey {
        key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<BTreeMap<String, String>>,
    },
    Oauth {
        access: String,
        #[serde(default)]
        refresh: String,
        /// Unix epoch seconds; `0` means no known expiry.
        #[serde(default)]
        expires: i64,
    },
}

/// Stored credentials keyed by provider id.
pub type AuthStore = BTreeMap<String, Credential>;

/// Declared providers and their models, walked in declaration order.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsConfig {
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub providers: IndexMap<String, ProviderConfig>,
}

/// One configured provider endpoint and its models.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    /// When true, send `api_key` as `Authorization: Bearer <key>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_header: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelDefinition>,
}

/// One model declaration under a provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelDefinition {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level_map: Option<ThinkingLevelMap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_thinking_levels: Option<Vec<ThinkingLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<ModelCost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<serde_json::Value>,
}

/// Whether the provider speaks the Anthropic Messages protocol (also the default protocol).
pub fn provider_is_anthropic_compatible(cfg: &ProviderConfig) -> bool {
    matches!(
        cfg.api.as_deref(),
        None | Some("") | Some("anthropic-messages")
    )
}

/// Whether the provider speaks the OpenAI Chat Completions protocol.
pub fn provider_is_openai_completions(cfg: &ProviderConfig) -> bool {
    matches!(cfg.api.as_deref(), Some("openai-completions"))
}

/// Whether the provider speaks the OpenAI Responses protocol.
pub fn provider_is_openai_responses(cfg: &ProviderConfig) -> bool {
    matches!(cfg.api.as_deref(), Some("openai-responses"))
}

/// Whether the provider speaks the OpenAI Codex Responses protocol.
pub fn provider_is_openai_codex(cfg: &ProviderConfig) -> bool {
    matches!(cfg.api.as_deref(), Some("openai-codex-responses"))
}

/// The wire protocol declared by `cfg`, or `None` for an unknown protocol name.
pub(crate) fn provider_api(cfg: &ProviderConfig) -> Option<Api> {
    if provider_is_anthropic_compatible(cfg) {
        Some(Api::AnthropicMessages)
    } else if provider_is_openai_completions(cfg) {
        Some(Api::OpenaiCompletions)
    } else if provider_is_openai_responses(cfg) {
        Some(Api::OpenaiResponses)
    } else if provider_is_openai_codex(cfg) {
        Some(Api::OpenaiCodexResponses)
    } else {
        None
    }
}

/// The endpoint a protocol uses when neither the provider nor the model declares one.
pub(crate) fn default_base_url(api: &Api) -> &'static str {
    match api {
        Api::AnthropicMessages => ANTHROPIC_DEFAULT_BASE_URL,
        Api::OpenaiCodexResponses => OPENAI_CODEX_DEFAULT_BASE_URL,
        _ => OPENAI_DEFAULT_BASE_URL,
    }
}

/// Builds the private model definitions of one provider. Returns `None` for an unknown protocol.
pub fn provider_to_models(
    provider_id: &str,
    cfg: &ProviderConfig,
    values: &dyn ValueSource,
) -> Option<Vec<Model>> {
    let api = provider_api(cfg)?;
    let provider_base = cfg
        .base_url
        .clone()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| default_base_url(&api).to_string());
    let mut merged = Vec::with_capacity(cfg.models.len());
    for def in &cfg.models {
        let base_url = def
            .base_url
            .clone()
            .filter(|url| !url.is_empty())
            .unwrap_or_else(|| provider_base.clone());
        let name = def.name.clone().unwrap_or_else(|| def.id.clone());
        let mut model = Model::new(def.id.clone(), name, api.clone(), provider_id, base_url);
        model.reasoning = def.reasoning.unwrap_or_else(|| {
            def.supported_thinking_levels
                .as_ref()
                .is_some_and(|levels| levels.iter().any(|level| *level != ThinkingLevel::Off))
        });
        model.thinking_level_map = def.thinking_level_map.clone();
        model.supported_thinking_levels = def.supported_thinking_levels.clone();
        model.context_window = def.context_window.unwrap_or(0);
        model.max_tokens = def.max_tokens.unwrap_or(0);
        if let Some(cost) = &def.cost {
            model.cost = cost.clone();
            model.cost_configured = true;
        }
        model.input = parse_input_modalities(def.input.as_deref());
        // Provider headers are the more specific endpoint declaration and win on conflict.
        let mut headers = BTreeMap::new();
        if let Some(declared) = &def.headers {
            headers.extend(resolve_headers(declared, None, values));
        }
        if let Some(declared) = &cfg.headers {
            headers.extend(resolve_headers(declared, None, values));
        }
        if let Some(value) = def.compat.clone() {
            match api {
                Api::OpenaiResponses | Api::OpenaiCodexResponses => {
                    if let Ok(compat) = serde_json::from_value::<OpenaiResponsesCompat>(value) {
                        model.compat = Some(StreamingProtocolCompat::OpenaiResponses(compat));
                    }
                }
                Api::OpenaiCompletions => {
                    if let Ok(compat) = serde_json::from_value::<OpenaiCompletionsCompat>(
                        normalize_completions_compat(value),
                    ) {
                        model.compat = Some(StreamingProtocolCompat::OpenaiCompletions(compat));
                    }
                }
                Api::AnthropicMessages => {
                    if let Ok(compat) = serde_json::from_value::<AnthropicMessagesCompat>(value) {
                        model.compat = Some(StreamingProtocolCompat::AnthropicMessages(compat));
                    }
                }
                _ => {}
            }
        }
        if !headers.is_empty() {
            model.headers = Some(headers);
        }
        merged.push(model);
    }
    Some(merged)
}

fn parse_input_modalities(input: Option<&[String]>) -> Vec<InputModality> {
    let Some(list) = input else {
        return vec![InputModality::Text];
    };
    let mut modalities: Vec<InputModality> = list
        .iter()
        .filter_map(|entry| match entry.to_ascii_lowercase().as_str() {
            "text" => Some(InputModality::Text),
            "image" => Some(InputModality::Image),
            _ => None,
        })
        .collect();
    if modalities.is_empty() {
        modalities.push(InputModality::Text);
    }
    modalities
}

/// The field accepted in place of `requiresReasoningContent` by older completions configs.
const REASONING_CONTENT_ALIAS: &str = "requiresReasoningContentOnAssistantMessages";

fn normalize_completions_compat(mut value: serde_json::Value) -> serde_json::Value {
    if let Some(fields) = value.as_object_mut() {
        if let Some(alias) = fields.remove(REASONING_CONTENT_ALIAS) {
            fields.entry("requiresReasoningContent").or_insert(alias);
        }
    }
    value
}

/// Compatibility diagnostics for every declared model's `compat` block.
///
/// Reports unknown fields and type mismatches. The error text is reduced to the expected-type
/// suffix so a value pasted into the wrong field never reaches the diagnostic output.
pub fn model_compat_warnings(config: &ModelsConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    for (provider, cfg) in &config.providers {
        let defaults = match cfg.api.as_deref() {
            Some("openai-completions") => serde_json::to_value(OpenaiCompletionsCompat::default())
                .expect("compat defaults serialize"),
            Some("openai-responses") | Some("openai-codex-responses") => {
                serde_json::to_value(OpenaiResponsesCompat::default())
                    .expect("compat defaults serialize")
            }
            _ if provider_is_anthropic_compatible(cfg) => {
                serde_json::to_value(AnthropicMessagesCompat::default())
                    .expect("compat defaults serialize")
            }
            _ => continue,
        };
        for model in &cfg.models {
            let Some(value) = &model.compat else {
                continue;
            };
            let context = format!("provider {provider:?}, model {:?}, compat", model.id);
            if let Some(fields) = value.as_object() {
                if provider_is_openai_completions(cfg) {
                    if let (Some(native), Some(alias)) = (
                        fields.get("requiresReasoningContent"),
                        fields.get(REASONING_CONTENT_ALIAS),
                    ) {
                        if native != alias {
                            warnings.push(format!(
                                "{context}: conflicting reasoning-content flags; requiresReasoningContent takes precedence"
                            ));
                        }
                    }
                }
                for key in fields.keys() {
                    let alias =
                        provider_is_openai_completions(cfg) && key == REASONING_CONTENT_ALIAS;
                    if defaults.get(key).is_none() && !alias {
                        warnings.push(format!("{context}: unknown field {key:?}; ignored"));
                    }
                }
            }
            let parsed = if provider_is_openai_completions(cfg) {
                serde_json::from_value::<OpenaiCompletionsCompat>(normalize_completions_compat(
                    value.clone(),
                ))
                .map(|_| ())
            } else if provider_is_anthropic_compatible(cfg) {
                serde_json::from_value::<AnthropicMessagesCompat>(value.clone()).map(|_| ())
            } else {
                serde_json::from_value::<OpenaiResponsesCompat>(value.clone()).map(|_| ())
            };
            if let Err(error) = parsed {
                let error = error.to_string();
                let expected = error
                    .rsplit_once(", expected ")
                    .map_or("a valid compat object", |(_, expected)| expected);
                warnings.push(format!(
                    "{context}: invalid configuration; expected {expected}; compat ignored"
                ));
            }
        }
    }
    warnings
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

    fn provider(api: Option<&str>, models: Vec<ModelDefinition>) -> ProviderConfig {
        ProviderConfig {
            name: None,
            base_url: None,
            api_key: None,
            api: api.map(str::to_string),
            headers: None,
            auth_header: None,
            models,
        }
    }

    fn definition(id: &str) -> ModelDefinition {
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

    #[test]
    fn protocol_defaults_and_model_endpoint_precedence() {
        let mut anthropic = provider(None, vec![definition("claude")]);
        assert!(provider_is_anthropic_compatible(&anthropic));
        assert_eq!(provider_api(&anthropic), Some(Api::AnthropicMessages));
        anthropic.api = Some(String::new());
        assert_eq!(provider_api(&anthropic), Some(Api::AnthropicMessages));

        let completions = provider(Some("openai-completions"), vec![definition("gpt")]);
        let models = provider_to_models("custom", &completions, &values(&[])).unwrap();
        assert_eq!(models[0].api, Api::OpenaiCompletions);
        assert_eq!(models[0].base_url, OPENAI_DEFAULT_BASE_URL);

        let responses = provider(Some("openai-responses"), vec![definition("o")]);
        assert_eq!(
            provider_to_models("custom", &responses, &values(&[])).unwrap()[0].base_url,
            OPENAI_DEFAULT_BASE_URL
        );

        let codex = provider(Some("openai-codex-responses"), vec![definition("c")]);
        assert_eq!(
            provider_to_models("openai", &codex, &values(&[])).unwrap()[0].base_url,
            OPENAI_CODEX_DEFAULT_BASE_URL
        );

        let unknown = provider(Some("mystery"), vec![definition("m")]);
        assert!(provider_to_models("custom", &unknown, &values(&[])).is_none());

        let mut nested = provider(Some("openai-completions"), vec![definition("m")]);
        nested.base_url = Some("https://gateway.example/v1".into());
        nested.models[0].base_url = Some("https://model.example/v1".into());
        let models = provider_to_models("gateway", &nested, &values(&[])).unwrap();
        assert_eq!(models[0].base_url, "https://model.example/v1");
        nested.models[0].base_url = None;
        let models = provider_to_models("gateway", &nested, &values(&[])).unwrap();
        assert_eq!(models[0].base_url, "https://gateway.example/v1");
    }

    #[test]
    fn model_flags_input_and_headers_merge_provider_last() {
        let mut def = definition("vision");
        def.supported_thinking_levels = Some(vec![ThinkingLevel::Off, ThinkingLevel::High]);
        def.input = Some(vec!["IMAGE".into(), "text".into(), "audio".into()]);
        def.thinking_level_map = None;
        def.headers = Some(BTreeMap::from([
            ("x-model".to_string(), "model".to_string()),
            ("x-shared".to_string(), "from-model".to_string()),
            ("x-env".to_string(), "$TOKEN".to_string()),
        ]));
        let mut cfg = provider(Some("openai-completions"), vec![def]);
        cfg.headers = Some(BTreeMap::from([
            ("x-provider".to_string(), "provider".to_string()),
            ("x-shared".to_string(), "from-provider".to_string()),
            ("x-missing".to_string(), "$ABSENT".to_string()),
        ]));
        let models =
            provider_to_models("gateway", &cfg, &values(&[("TOKEN", "resolved")])).unwrap();
        let model = &models[0];
        assert_eq!(model.input, vec![InputModality::Image, InputModality::Text]);
        assert!(model.reasoning);
        let headers = model.headers.as_ref().unwrap();
        assert_eq!(headers["x-model"], "model");
        assert_eq!(headers["x-provider"], "provider");
        assert_eq!(headers["x-shared"], "from-provider");
        assert_eq!(headers["x-env"], "resolved");
        assert!(!headers.contains_key("x-missing"));

        let mut silent = definition("plain");
        silent.input = Some(vec!["audio".into()]);
        let models = provider_to_models(
            "gateway",
            &provider(Some("openai-completions"), vec![silent]),
            &values(&[]),
        )
        .unwrap();
        assert!(!models[0].reasoning);
        assert_eq!(models[0].input, vec![InputModality::Text]);
    }

    #[test]
    fn malformed_compat_is_ignored_without_blocking_models() {
        let mut def = definition("m");
        def.compat = Some(serde_json::json!({ "supportsStore": "not-a-bool" }));
        let models = provider_to_models(
            "gateway",
            &provider(Some("openai-completions"), vec![def]),
            &values(&[]),
        )
        .unwrap();
        assert!(models[0].compat.is_none());

        let mut def = definition("m");
        def.compat = Some(serde_json::json!({ "requiresReasoningContent": true }));
        let models = provider_to_models(
            "gateway",
            &provider(Some("openai-completions"), vec![def]),
            &values(&[]),
        )
        .unwrap();
        assert!(matches!(
            models[0].compat,
            Some(StreamingProtocolCompat::OpenaiCompletions(ref compat))
                if compat.requires_reasoning_content == Some(true)
        ));
    }

    #[test]
    fn compat_warnings_report_unknown_and_mistyped_fields_without_echoing_values() {
        let mut unknown = definition("m");
        unknown.compat = Some(serde_json::json!({ "notAField": 1 }));
        let mut mistyped = definition("n");
        mistyped.compat = Some(serde_json::json!({ "supportsStore": "sk-secret-value" }));
        let config = ModelsConfig {
            providers: IndexMap::from([(
                "gateway".to_string(),
                provider(Some("openai-completions"), vec![unknown, mistyped]),
            )]),
        };
        let warnings = model_compat_warnings(&config);
        assert!(warnings
            .iter()
            .any(|warning| warning.contains("unknown field \"notAField\"")));
        let type_warning = warnings
            .iter()
            .find(|warning| warning.contains("invalid configuration"))
            .expect("type mismatch warning");
        assert!(
            type_warning.contains("expected a boolean"),
            "{type_warning}"
        );
        assert!(!type_warning.contains("sk-secret-value"), "{type_warning}");
    }
}
