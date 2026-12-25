//! 可重放的 JSON 请求与受限 HTTP 错误正文读取。
//!
//! 请求体预先序列化为可 `try_clone()` 的 `reqwest::Request`，重试时无需重新序列化。
//! 非 2xx 响应的正文流式读取，上限 16 KiB 并受空闲超时保护，同时带出 `retry-after`
//! 等重试相关响应头给重试器。

use std::time::Duration;

/// HTTP 错误正文读取上限。
pub const HTTP_ERROR_BODY_LIMIT: usize = 16 * 1024;

/// 一次已序列化、可重放的请求。
pub(crate) struct PreparedJsonRequest {
    client: reqwest::Client,
    request: reqwest::Request,
}

impl PreparedJsonRequest {
    /// 把 `body` 序列化为 JSON 请求体并构建请求。
    pub(crate) fn new<T: serde::Serialize + ?Sized>(
        builder: reqwest::RequestBuilder,
        body: &T,
    ) -> Result<Self, reqwest::Error> {
        let (client, request) = builder.json(body).build_split();
        Ok(Self {
            client,
            request: request?,
        })
    }

    /// 发送请求；2xx 返回响应，否则把状态码与响应头转成重试分类结果。
    pub(crate) async fn send(
        &self,
        idle_timeout: Option<Duration>,
    ) -> Result<reqwest::Response, crate::llm::error::AiError> {
        let request = self
            .request
            .try_clone()
            .ok_or_else(|| crate::llm::error::AiError::Provider {
                code: "request_not_replayable".into(),
                message: "encoded JSON request is not replayable".into(),
            })?;
        let response = self
            .client
            .execute(request)
            .await
            .map_err(transport_error)?;
        if response.status().is_success() {
            Ok(response)
        } else {
            Err(read_http_error(response, idle_timeout).await)
        }
    }
}

/// 从非 2xx 响应读取错误正文，即使正文卡住、超限或传输中断也保留已收到的文本与状态码。
async fn read_http_error(
    mut response: reqwest::Response,
    idle_timeout: Option<Duration>,
) -> crate::llm::error::AiError {
    use crate::llm::error::AiError;

    let status = Some(response.status().as_u16());
    let retry_after = header_string(response.headers(), "retry-after");
    let retry_after_ms = header_string(response.headers(), "retry-after-ms");
    let x_should_retry = header_string(response.headers(), "x-should-retry");

    let mut body = Vec::new();
    let note = loop {
        let next_chunk = async {
            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) if chunk.is_empty() => continue,
                    result => break result,
                }
            }
        };
        let result = match idle_timeout {
            Some(duration) => match tokio::time::timeout(duration, next_chunk).await {
                Ok(result) => result,
                Err(_) => break Some(format!("HTTP error body idle timeout after {duration:?}")),
            },
            None => next_chunk.await,
        };
        let chunk = match result {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break None,
            Err(error) => {
                let error = error.without_url();
                break Some(format!("error reading HTTP error body: {error}"));
            }
        };
        let remaining = HTTP_ERROR_BODY_LIMIT - body.len();
        if chunk.len() > remaining {
            body.extend_from_slice(&chunk[..remaining]);
            break Some(format!(
                "HTTP error body truncated after {HTTP_ERROR_BODY_LIMIT} bytes"
            ));
        }
        body.extend_from_slice(&chunk);
    };

    let mut message = String::from_utf8(body)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
    if let Some(note) = note {
        if !message.is_empty() {
            message.push('\n');
        }
        message.push('[');
        message.push_str(&note);
        message.push(']');
    }
    let _ = (retry_after, retry_after_ms, x_should_retry);
    AiError::Http { status, message }
}

fn header_string(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// 保留可诊断的传输错误信息，同时不把端点凭证、查询串、请求头或任意源错误文本带出。
fn transport_error(error: reqwest::Error) -> crate::llm::error::AiError {
    use std::error::Error;
    use std::fmt::Write;

    let error = error.without_url();
    let mut message = format!(
        "http transport error (connect={}, timed_out={}, request={}, body={}): {}",
        error.is_connect(),
        error.is_timeout(),
        error.is_request(),
        error.is_body(),
        error,
    );
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            let _ = write!(
                message,
                "; io_kind={:?}, os_error={:?}",
                io.kind(),
                io.raw_os_error()
            );
        }
        source = cause.source();
    }
    crate::llm::error::AiError::Http {
        status: None,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    async fn http_error_fixture(
        status: u16,
        body: Vec<u8>,
        missing_bytes: usize,
        hold_open: bool,
    ) -> (PreparedJsonRequest, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            loop {
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                line.clear();
            }
            let headers = format!(
                "HTTP/1.1 {status} Fixture Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len() + missing_bytes,
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            socket.write_all(&body).await.unwrap();
            if hold_open {
                std::future::pending::<()>().await;
            }
            socket.shutdown().await.unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = PreparedJsonRequest::new(
            client
                .get(format!("http://{address}/"))
                .timeout(Duration::from_secs(5)),
            &(),
        )
        .unwrap();
        (request, server)
    }

    #[tokio::test]
    async fn complete_error_body_is_preserved() {
        let body = "é".repeat(HTTP_ERROR_BODY_LIMIT / 2);
        let (request, server) = http_error_fixture(400, body.as_bytes().to_vec(), 0, false).await;
        let error = request.send(None).await.unwrap_err();
        server.await.unwrap();
        assert!(!error.is_retryable());
        assert_eq!(
            error,
            crate::llm::error::AiError::Http {
                status: Some(400),
                message: body,
            }
        );
    }

    #[tokio::test]
    async fn oversized_error_body_is_truncated_and_still_retryable() {
        let prefix = "a".repeat(HTTP_ERROR_BODY_LIMIT - 1);
        let body = format!("{prefix}é{}", "omitted".repeat(4096));
        let (request, server) = http_error_fixture(503, body.into_bytes(), 0, false).await;
        let error = request.send(None).await.unwrap_err();
        server.abort();
        let _ = server.await;
        assert!(error.is_retryable());
        assert!(error.to_string().contains("truncated after"));
    }

    #[tokio::test]
    async fn connection_failure_keeps_os_cause_but_not_request_url() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = PreparedJsonRequest::new(
            client
                .post(format!(
                    "http://user:fixture-sentinel@{address}/private-path?key=fixture-query"
                ))
                .timeout(std::time::Duration::from_secs(2)),
            &(),
        )
        .unwrap();
        let error = request.send(None).await.unwrap_err();
        assert!(error.is_retryable());
        let text = error.to_string();
        assert!(
            text.contains("connect=true") || text.contains("timed_out=true"),
            "{text}"
        );
        for sensitive in [
            "fixture-sentinel",
            "fixture-query",
            "private-path",
            &address.to_string(),
        ] {
            assert!(!text.contains(sensitive), "{text}");
        }
    }

    struct Counted<'a>(&'a AtomicUsize);
    impl serde::Serialize for Counted<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            self.0.fetch_add(1, Ordering::SeqCst);
            serializer.serialize_str(&"history 🐈\n".repeat(1024))
        }
    }

    #[test]
    fn retry_clones_share_encoded_bytes_and_preserve_custom_headers() {
        let calls = AtomicUsize::new(0);
        let client = reqwest::Client::new();
        let prepared = PreparedJsonRequest::new(
            client
                .post("http://127.0.0.1/request")
                .header("Content-Type", "application/x-1z-json")
                .header("x-test", "kept")
                .timeout(std::time::Duration::from_secs(7)),
            &Counted(&calls),
        )
        .unwrap();
        for _ in 0..8 {
            let request = prepared.request.try_clone().unwrap();
            let bytes = request.body().unwrap().as_bytes().unwrap();
            assert_eq!(
                bytes.as_ptr(),
                prepared
                    .request
                    .body()
                    .unwrap()
                    .as_bytes()
                    .unwrap()
                    .as_ptr()
            );
            assert_eq!(request.headers()["x-test"], "kept");
            assert_eq!(request.timeout(), Some(&std::time::Duration::from_secs(7)));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
