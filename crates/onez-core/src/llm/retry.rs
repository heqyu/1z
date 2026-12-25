//! 可取消的指数退避重试策略。
//!
//! 内置 HTTP 请求按状态码分类重试，退避从 500ms 起每次翻倍、上限 8 秒。
//! 服务端返回的 `retry-after` / `retry-after-ms` 受 `max_retry_delay`（默认 60 秒）约束；
//! 服务端要求超过上限时直接报错，绝不无限等待。

use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::llm::error::AiError;

const DEFAULT_MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

/// 参与重试分类的服务商错误信息。
#[derive(Debug, Clone)]
pub struct ProviderRequestError {
    pub status: Option<u16>,
    pub message: String,
    /// `retry-after` 原始值，延迟计算按数字秒解析。
    pub retry_after: Option<String>,
    /// `retry-after-ms` 原始值。
    pub retry_after_ms: Option<String>,
    /// `x-should-retry` 响应头。
    pub x_should_retry: Option<String>,
}

impl ProviderRequestError {
    /// 重试判定：`x-should-retry` 优先；其次无状态码（传输级）或 408/409/429/>=500。
    pub fn is_retryable(&self) -> bool {
        match self.x_should_retry.as_deref() {
            Some("true") => return true,
            Some("false") => return false,
            _ => {}
        }
        match self.status {
            None => true,
            Some(s) => matches!(s, 408 | 409 | 429) || s >= 500,
        }
    }
}

impl From<&AiError> for ProviderRequestError {
    fn from(err: &AiError) -> Self {
        match err {
            AiError::Http { status, message } => ProviderRequestError {
                status: *status,
                message: message.clone(),
                retry_after: None,
                retry_after_ms: None,
                x_should_retry: None,
            },
            other => ProviderRequestError {
                status: None,
                message: other.to_string(),
                retry_after: None,
                retry_after_ms: None,
                x_should_retry: Some("false".into()),
            },
        }
    }
}

/// 计算下一次重试前的等待时间。
pub fn retry_delay(
    err: &ProviderRequestError,
    retry_index: u32,
    max_retry_delay: Option<Duration>,
) -> Result<Duration, AiError> {
    let cap = max_retry_delay.unwrap_or(DEFAULT_MAX_RETRY_DELAY);

    if let Some(raw) = err.retry_after_ms.as_deref() {
        if let Ok(value) = raw.trim().parse::<f64>() {
            let delay = Duration::from_millis(value as u64);
            return validate_server_delay(delay, cap, &err.message);
        }
    }

    if let Some(raw) = err.retry_after.as_deref() {
        if let Ok(seconds) = raw.trim().parse::<f64>() {
            let delay = Duration::from_millis((seconds * 1000.0) as u64);
            return validate_server_delay(delay, cap, &err.message);
        }
    }

    let exp = (0.5f64 * 2f64.powi(retry_index as i32)).min(8.0);
    Ok(Duration::from_millis((exp * 1000.0) as u64))
}

fn validate_server_delay(
    delay: Duration,
    cap: Duration,
    provider_message: &str,
) -> Result<Duration, AiError> {
    if cap > Duration::ZERO && delay > cap {
        return Err(AiError::Provider {
            code: "retry_after_exceeds_cap".to_string(),
            message: format!(
                "Server requested {}s retry delay (max: {}s). {}",
                delay.as_secs(),
                cap.as_secs(),
                provider_message
            ),
        });
    }
    Ok(delay)
}

/// 可取消的等待：`token` 在等待期间取消则立即返回 `AiError::Abort`。
async fn abortable_sleep(delay: Duration, token: &CancellationToken) -> Result<(), AiError> {
    if token.is_cancelled() {
        return Err(AiError::Abort {
            message: "Request aborted".to_string(),
        });
    }
    tokio::select! {
        _ = tokio::time::sleep(delay) => Ok(()),
        _ = token.cancelled() => Err(AiError::Abort {
            message: "Request aborted".to_string(),
        }),
    }
}

/// 以重试策略执行 `request`。
///
/// `max_retries = None` 或 `Some(0)` 只发一次请求；可重试错误按指数退避重试，
/// 退避期间的取消立即返回 `AiError::Abort`。
pub async fn retry_provider_request<T, F, Fut>(
    request: F,
    max_retries: Option<u32>,
    max_retry_delay: Option<Duration>,
    token: &CancellationToken,
) -> Result<T, AiError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<T, AiError>>,
{
    let max_retries = max_retries.unwrap_or(0);
    let mut retries_remaining = max_retries;

    loop {
        let result = tokio::select! {
            biased;
            _ = token.cancelled() => return Err(AiError::Abort {
                message: "Request aborted".to_string(),
            }),
            result = async { request().await } => result,
        };
        match result {
            Ok(v) => return Ok(v),
            Err(err) => {
                if token.is_cancelled() {
                    return Err(AiError::Abort {
                        message: "Request aborted".to_string(),
                    });
                }
                if retries_remaining == 0 {
                    return Err(err);
                }
                if !err.is_retryable() {
                    return Err(err);
                }
                let req_err = ProviderRequestError::from(&err);
                let retry_index = max_retries - retries_remaining;
                retries_remaining -= 1;
                let delay = retry_delay(&req_err, retry_index, max_retry_delay)?;
                abortable_sleep(delay, token).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test]
    async fn retries_retryable_errors_until_success() {
        let attempts = AtomicU32::new(0);
        let result: Result<u32, AiError> = retry_provider_request(
            || {
                let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    if n < 3 {
                        Err(AiError::Http {
                            status: Some(429),
                            message: "slow down".into(),
                        })
                    } else {
                        Ok(n)
                    }
                }
            },
            Some(5),
            Some(Duration::from_millis(5)),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(result.unwrap(), 3);
    }

    #[tokio::test]
    async fn non_retryable_error_fails_immediately() {
        let attempts = AtomicU32::new(0);
        let result: Result<(), AiError> = retry_provider_request(
            || {
                attempts.fetch_add(1, Ordering::SeqCst);
                async move {
                    Err(AiError::Http {
                        status: Some(400),
                        message: "bad".into(),
                    })
                }
            },
            Some(3),
            None,
            &CancellationToken::new(),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cancel_during_backoff_aborts_immediately() {
        let token = CancellationToken::new();
        let signal = token.clone();
        let task = tokio::spawn(async move {
            retry_provider_request::<(), _, _>(
                || async {
                    Err(AiError::Http {
                        status: Some(500),
                        message: "boom".into(),
                    })
                },
                Some(5),
                Some(Duration::from_secs(30)),
                &token,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        signal.cancel();
        let error = task.await.unwrap().unwrap_err();
        assert!(error.is_abort());
    }

    #[test]
    fn server_delays_are_parsed_and_capped() {
        let error = ProviderRequestError {
            status: Some(429),
            message: "limited".into(),
            retry_after: Some("2".into()),
            retry_after_ms: None,
            x_should_retry: Some("true".into()),
        };
        assert_eq!(
            retry_delay(&error, 0, None).unwrap(),
            Duration::from_millis(2000)
        );
        let big = ProviderRequestError {
            retry_after: Some("120".into()),
            ..error
        };
        let err = retry_delay(&big, 0, None).unwrap_err();
        match err {
            AiError::Provider { code, .. } => assert_eq!(code, "retry_after_exceeds_cap"),
            other => panic!("unexpected: {other}"),
        }
        let ms = ProviderRequestError {
            status: Some(429),
            message: "limited".into(),
            retry_after: None,
            retry_after_ms: Some("250".into()),
            x_should_retry: None,
        };
        assert_eq!(
            retry_delay(&ms, 0, None).unwrap(),
            Duration::from_millis(250)
        );
    }

    #[test]
    fn x_should_retry_overrides_status() {
        let force_retry = ProviderRequestError {
            status: Some(400),
            message: "m".into(),
            retry_after: None,
            retry_after_ms: None,
            x_should_retry: Some("true".into()),
        };
        assert!(force_retry.is_retryable());
        let force_stop = ProviderRequestError {
            status: Some(500),
            x_should_retry: Some("false".into()),
            ..force_retry
        };
        assert!(!force_stop.is_retryable());
    }
}
