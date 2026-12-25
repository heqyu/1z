//! 协议层统一错误类型 `AiError` 与重试分类。
//!
//! 服务商把线协议失败转换成 `AiError`，再编码成 `AssistantMessageEvent::Error`，
//! 因此事件流永远以终态事件收尾而不 panic。智能体循环通过 `Display` 前缀与
//! 静态分类器判断是否自动续聊或重试。

use std::fmt;

const HTTP_STATUS_ERROR_PREFIX: &str = "http error ";
const SSE_ERROR_PREFIX: &str = "sse error: ";
const SSE_BODY_INTERRUPTED: &str = "interrupted sse body: ";
const SSE_BODY_READ_FAILED: &str = "error reading sse body: ";

/// 协议层可能抛出的全部失败原因。
#[derive(Debug, Clone, PartialEq)]
pub enum AiError {
    /// HTTP 传输失败：无状态码表示连接级错误，有状态码表示非 2xx 响应。
    Http { status: Option<u16>, message: String },
    /// SSE 响应体读取、解析或流损坏。
    Sse { message: String },
    /// 认证失败（缺少或失效的密钥）。
    Auth { message: String },
    /// 调用方通过取消令牌中止。
    Abort { message: String },
    /// 工具参数 JSON Schema 校验失败。
    Schema { message: String },
    /// 服务商返回的结构化错误。
    Provider { code: String, message: String },
    /// 用量或费用计算失败。
    Usage { message: String },
}

impl fmt::Display for AiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AiError::Http {
                status: Some(s),
                message,
            } => write!(f, "{HTTP_STATUS_ERROR_PREFIX}{s}: {message}"),
            AiError::Http {
                status: None,
                message,
            } => write!(f, "http error: {message}"),
            AiError::Sse { message } => write!(f, "{SSE_ERROR_PREFIX}{message}"),
            AiError::Auth { message } => write!(f, "auth error: {message}"),
            AiError::Abort { message } => write!(f, "abort error: {message}"),
            AiError::Schema { message } => write!(f, "schema error: {message}"),
            AiError::Provider { code, message } => write!(f, "provider error [{code}]: {message}"),
            AiError::Usage { message } => write!(f, "usage error: {message}"),
        }
    }
}

impl std::error::Error for AiError {}

impl AiError {
    /// 从已渲染到助手错误消息里的 HTTP 状态码恢复可重试判定。
    pub fn http_status_retryability(message: &str) -> Option<bool> {
        let (status, _) = message
            .strip_prefix(HTTP_STATUS_ERROR_PREFIX)?
            .split_once(": ")?;
        status.parse().ok().map(Self::is_retryable_http_status)
    }

    /// 这些状态码表示瞬时故障，可原样重发请求。
    fn is_retryable_http_status(status: u16) -> bool {
        matches!(status, 408 | 409 | 429) || status >= 500
    }

    /// 构造 SSE 响应体读取错误。`interrupted` 为真表示连接中断或超时（可重试），
    /// 否则是响应体内容或协议错误（不可重试）。
    pub(crate) fn sse_body_read_error(detail: String, interrupted: bool) -> Self {
        let prefix = if interrupted {
            SSE_BODY_INTERRUPTED
        } else {
            SSE_BODY_READ_FAILED
        };
        Self::Sse {
            message: format!("{prefix}{detail}"),
        }
    }

    /// 从已渲染到助手错误消息里的 SSE 读错恢复可重试判定；其他错误返回 `None`。
    pub fn sse_body_retryability(message: &str) -> Option<bool> {
        let detail = message.strip_prefix(SSE_ERROR_PREFIX)?;
        if detail.starts_with(SSE_BODY_INTERRUPTED) {
            Some(true)
        } else if detail.starts_with(SSE_BODY_READ_FAILED) {
            Some(false)
        } else {
            None
        }
    }

    /// 本次调用是否因取消令牌中止。
    pub fn is_abort(&self) -> bool {
        matches!(self, AiError::Abort { .. })
    }

    /// 是否符合重试条件：408/409/429/>=500，以及无状态码的传输级错误。
    pub fn is_retryable(&self) -> bool {
        match self {
            AiError::Http {
                status: Some(s), ..
            } => Self::is_retryable_http_status(*s),
            AiError::Http { status: None, .. } => true,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_prefix_contract() {
        let http = AiError::Http {
            status: Some(429),
            message: "too many".into(),
        };
        assert_eq!(http.to_string(), "http error 429: too many");
        let sse = AiError::Sse {
            message: "broken".into(),
        };
        assert_eq!(sse.to_string(), "sse error: broken");
    }

    #[test]
    fn retryability_classification_round_trips_through_display() {
        for (status, retry) in [(408, true), (409, true), (429, true), (500, true), (503, true), (400, false), (401, false)] {
            let error = AiError::Http {
                status: Some(status),
                message: "m".into(),
            };
            assert_eq!(error.is_retryable(), retry);
            assert_eq!(
                AiError::http_status_retryability(&error.to_string()),
                Some(retry)
            );
        }
        assert_eq!(AiError::http_status_retryability("other"), None);
    }

    #[test]
    fn sse_body_retryability_distinguishes_interrupted_and_read_failure() {
        let interrupted = AiError::sse_body_read_error("eof".into(), true);
        assert_eq!(
            AiError::sse_body_retryability(&interrupted.to_string()),
            Some(true)
        );
        let failed = AiError::sse_body_read_error("bad".into(), false);
        assert_eq!(
            AiError::sse_body_retryability(&failed.to_string()),
            Some(false)
        );
        assert_eq!(AiError::sse_body_retryability("http error 500: x"), None);
    }
}
