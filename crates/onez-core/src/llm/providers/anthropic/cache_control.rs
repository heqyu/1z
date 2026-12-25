//! Anthropic 提示缓存的 `cache_control` 决策与断点块构造。

use crate::llm::model::{AnthropicMessagesCompat, Model, StreamingProtocolCompat};
use crate::llm::provider::CacheRetention;
use serde::{Deserialize, Serialize};

/// 附在可缓存内容上的 `cache_control` 块。
///
/// - `{ type: "ephemeral" }`：默认 5 分钟保留。
/// - `{ type: "ephemeral", ttl: "1h" }`：1 小时保留，仅当模型支持长缓存时使用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CacheControlEphemeral {
    #[serde(rename = "type")]
    pub kind: EphemeralType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<EphemeralTtl>,
}

/// `type: "ephemeral"` 标记。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EphemeralType;
impl Serialize for EphemeralType {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("ephemeral")
    }
}
impl<'de> Deserialize<'de> for EphemeralType {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s != "ephemeral" {
            return Err(serde::de::Error::custom(format!(
                "expected \"ephemeral\", got {s:?}"
            )));
        }
        Ok(Self)
    }
}

/// `ttl: "1h"` 标记。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EphemeralTtl;
impl Serialize for EphemeralTtl {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("1h")
    }
}
impl<'de> Deserialize<'de> for EphemeralTtl {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s != "1h" {
            return Err(serde::de::Error::custom(format!(
                "expected \"1h\", got {s:?}"
            )));
        }
        Ok(Self)
    }
}

/// 本次请求的缓存保留决策；`None` 只在关闭缓存时出现。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheControlOption {
    pub retention: CacheRetention,
    pub cache_control: Option<CacheControlEphemeral>,
}

impl CacheControlOption {
    pub fn has_block(&self) -> bool {
        self.cache_control.is_some()
    }
}

/// 按模型兼容开关与调用方保留倾向生成 `cache_control` 块。
pub fn get_cache_control(model: &Model, cache_retention: CacheRetention) -> CacheControlOption {
    if matches!(cache_retention, CacheRetention::None) {
        return CacheControlOption {
            retention: cache_retention,
            cache_control: None,
        };
    }

    let supports_long = model
        .compat
        .as_ref()
        .and_then(|c| match c {
            StreamingProtocolCompat::AnthropicMessages(a) => Some(a),
            _ => None,
        })
        .map(|c: &AnthropicMessagesCompat| c.long_cache_retention())
        .unwrap_or(true);

    let ttl = if matches!(cache_retention, CacheRetention::Long) && supports_long {
        Some(EphemeralTtl)
    } else {
        None
    };

    CacheControlOption {
        retention: cache_retention,
        cache_control: Some(CacheControlEphemeral {
            kind: EphemeralType,
            ttl,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_with_long(supported: bool) -> Model {
        let mut model = Model::new("m", "M", crate::llm::Api::AnthropicMessages, "anthropic", "");
        model.compat = Some(StreamingProtocolCompat::AnthropicMessages(
            AnthropicMessagesCompat {
                supports_long_cache_retention: Some(supported),
                ..Default::default()
            },
        ));
        model
    }

    #[test]
    fn none_disables_and_long_uses_ttl_when_supported() {
        let model = model_with_long(true);
        assert!(!get_cache_control(&model, CacheRetention::None).has_block());
        let short = get_cache_control(&model, CacheRetention::Short);
        assert_eq!(short.cache_control.unwrap().ttl, None);
        let long = get_cache_control(&model, CacheRetention::Long);
        assert_eq!(long.cache_control.unwrap().ttl, Some(EphemeralTtl));
        let unsupported = model_with_long(false);
        assert_eq!(
            get_cache_control(&unsupported, CacheRetention::Long)
                .cache_control
                .unwrap()
                .ttl,
            None
        );
    }
}
