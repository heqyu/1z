//! SSE（Server-Sent Events）解码器：跨分包 UTF-8 重组、活动看门狗与取消联动。
//!
//! 直接消费 `reqwest::Response::bytes_stream()`，逐行切分并拼接 `data:` 行。
//! 注释行（`:` 开头）只重置空闲计时器，不积累内容，避免长连接内存增长。

use crate::llm::error::AiError;
use crate::llm::json_parse::parse_json_with_repair;
use bytes::{Buf, Bytes};
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

/// Anthropic 映射器消费的事件类型；其他事件名直接丢弃。
pub const ANTHROPIC_MESSAGE_EVENTS: &[&str] = &[
    "message_start",
    "message_delta",
    "message_stop",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
];

/// 解码出的一个 SSE 帧。
#[derive(Debug, Clone)]
pub struct ServerSentEvent {
    pub event: Option<String>,
    pub data: String,
    /// 事件帧内的非空行，用于解析诊断。
    pub raw: Vec<String>,
}

/// 行缓冲解码器的累加状态。
#[derive(Debug, Default)]
pub struct SseDecoderState {
    started: bool,
    event: Option<String>,
    data: Option<String>,
    raw: Vec<String>,
}

impl SseDecoderState {
    pub fn new() -> Self {
        Self::default()
    }

    /// 处理一行完整文本；空行触发事件刷新。
    pub fn decode_line(&mut self, line: &str) -> Option<ServerSentEvent> {
        // SSE 的 UTF-8 解码只在流的开头剥离一次 BOM；到达这里的行已是完整编码。
        let line = if std::mem::replace(&mut self.started, true) {
            line
        } else {
            line.strip_prefix('\u{feff}').unwrap_or(line)
        };
        if line.is_empty() {
            return self.flush();
        }

        self.raw.push(line.to_string());
        if line.starts_with(':') {
            // 注释/心跳行不参与事件，也不应长期累积。
            self.raw.pop();
            return None;
        }

        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        if field == "event" {
            self.event = Some(value.to_owned());
        } else if field == "data" {
            match &mut self.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => self.data = Some(value.to_owned()),
            }
        }

        None
    }

    /// 刷新挂起的事件。
    pub fn flush(&mut self) -> Option<ServerSentEvent> {
        if self.event.is_none() && self.data.is_none() {
            // 仅注释的帧不产生事件，其 raw 行也不保留。
            self.raw.clear();
            return None;
        }
        Some(ServerSentEvent {
            event: self.event.take(),
            data: self.data.take().unwrap_or_default(),
            raw: std::mem::take(&mut self.raw),
        })
    }
}

/// 基于 `reqwest` 响应体的拉取式 SSE 事件流。
pub struct SseEventStream {
    bytes_stream: futures::stream::BoxStream<'static, Result<Bytes, reqwest::Error>>,
    state: SseDecoderState,
    chunk: Bytes,
    partial_line: Vec<u8>,
    skip_lf: bool,
    signal: CancellationToken,
    idle_timeout: Option<std::time::Duration>,
    last_bytes_at: tokio::time::Instant,
    done: bool,
}

impl SseEventStream {
    pub fn new(response: reqwest::Response, signal: CancellationToken) -> Self {
        Self {
            bytes_stream: response.bytes_stream().boxed(),
            state: SseDecoderState::new(),
            chunk: Bytes::new(),
            partial_line: Vec::new(),
            skip_lf: false,
            signal,
            idle_timeout: Some(crate::llm::provider::DEFAULT_STREAM_IDLE_TIMEOUT),
            last_bytes_at: tokio::time::Instant::now(),
            done: false,
        }
    }

    /// 设置两块字节之间的最大静默时间。`None` 或零表示关闭看门狗。
    pub fn with_idle_timeout(mut self, timeout: Option<std::time::Duration>) -> Self {
        self.idle_timeout = timeout.filter(|value| !value.is_zero());
        self
    }

    fn decode_buffered_event(&mut self) -> Option<ServerSentEvent> {
        while !self.chunk.is_empty() {
            if std::mem::take(&mut self.skip_lf) && self.chunk[0] == b'\n' {
                self.chunk.advance(1);
            }
            let Some(end) = memchr::memchr2(b'\r', b'\n', &self.chunk) else {
                self.partial_line.extend_from_slice(&self.chunk);
                break;
            };

            // CR 与 LF 是 ASCII，不可能出现在 UTF-8 码点内部；整行到齐后再统一解码。
            self.skip_lf = self.chunk[end] == b'\r';
            let line = &self.chunk[..end];
            let event = if self.partial_line.is_empty() {
                self.state.decode_line(&String::from_utf8_lossy(line))
            } else {
                let mut line_buffer = std::mem::take(&mut self.partial_line);
                line_buffer.extend_from_slice(line);
                self.state
                    .decode_line(&String::from_utf8_lossy(&line_buffer))
            };
            self.chunk.advance(end + 1);
            if event.is_some() {
                return event;
            }
        }
        self.chunk = Bytes::new();
        None
    }

    /// 拉取下一个事件；响应体耗尽时返回 `Ok(None)`。
    pub async fn next_event(&mut self) -> Result<Option<ServerSentEvent>, AiError> {
        loop {
            if self.signal.is_cancelled() {
                return Err(AiError::Abort {
                    message: "Request was aborted".to_string(),
                });
            }
            if let Some(event) = self.decode_buffered_event() {
                return Ok(Some(event));
            }

            if self.done {
                let line = std::mem::take(&mut self.partial_line);
                if !line.is_empty() {
                    if let Some(event) = self.state.decode_line(&String::from_utf8_lossy(&line)) {
                        return Ok(Some(event));
                    }
                }
                return Ok(self.state.flush());
            }

            let next = tokio::select! {
                biased;
                _ = self.signal.cancelled() => {
                    return Err(AiError::Abort {
                        message: "Request was aborted".to_string(),
                    });
                }
                next = self.bytes_stream.next() => next,
                _ = async {
                    match self.idle_timeout.and_then(|timeout| self.last_bytes_at.checked_add(timeout)) {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    return Err(AiError::sse_body_read_error(
                        "stream idle timeout after no response bytes received".into(),
                        true,
                    ));
                }
            };

            match next {
                None => {
                    self.done = true;
                    continue;
                }
                Some(Err(e)) => {
                    if self.signal.is_cancelled() {
                        return Err(AiError::Abort {
                            message: "Request was aborted".to_string(),
                        });
                    }
                    use std::io::{Error, ErrorKind};

                    let mut interrupted = e.is_timeout();
                    let mut source = String::new();
                    let mut current: &(dyn std::error::Error + 'static) = &e;
                    while let Some(next) = current.source() {
                        // 同一包装既覆盖中断的响应体，也覆盖非法分帧，需要看 I/O 原因。
                        interrupted |= next.downcast_ref::<Error>().is_some_and(|cause| {
                            matches!(
                                cause.kind(),
                                ErrorKind::ConnectionAborted
                                    | ErrorKind::ConnectionReset
                                    | ErrorKind::BrokenPipe
                                    | ErrorKind::UnexpectedEof
                                    | ErrorKind::TimedOut
                            )
                        });
                        if !source.is_empty() {
                            source.push_str("; ");
                        }
                        source.push_str(&next.to_string());
                        current = next;
                    }
                    let detail = if source.is_empty() {
                        e.without_url().to_string()
                    } else {
                        format!("{} (caused by: {source})", e.without_url())
                    };
                    return Err(AiError::sse_body_read_error(detail, interrupted));
                }
                Some(Ok(chunk)) => {
                    if !chunk.is_empty() {
                        self.last_bytes_at = tokio::time::Instant::now();
                    }
                    self.chunk = chunk;
                }
            }
        }
    }
}

/// 解析一帧 SSE 为 Anthropic 事件：`event: error` 直接报错，非映射事件跳过，
/// 数据 JSON 解析失败返回带上下文的 `AiError::Sse`。
pub fn parse_anthropic_event(sse: &ServerSentEvent) -> Result<AnthropicEvent, AiError> {
    if sse.event.as_deref() == Some("error") {
        return Err(AiError::Provider {
            code: "sse_error".to_string(),
            message: sse.data.clone(),
        });
    }

    let event_name = match &sse.event {
        Some(name) if ANTHROPIC_MESSAGE_EVENTS.contains(&name.as_str()) => name.clone(),
        _ => return Ok(AnthropicEvent::Skipped),
    };

    let value: serde_json::Value = parse_json_with_repair(&sse.data).map_err(|e| AiError::Sse {
        message: format!(
            "Could not parse Anthropic SSE event {}: {}; data={}; raw={}",
            event_name,
            e,
            sse.data,
            sse.raw.join("\\n"),
        ),
    })?;

    Ok(AnthropicEvent::Message {
        event_type: event_name,
        payload: value,
    })
}

/// 解码后的 Anthropic SSE 事件；`Skipped` 覆盖注释、ping 与未知事件类型。
#[derive(Debug, Clone)]
pub enum AnthropicEvent {
    Message {
        event_type: String,
        payload: serde_json::Value,
    },
    Skipped,
}

impl AnthropicEvent {
    pub fn event_type(&self) -> Option<&str> {
        match self {
            AnthropicEvent::Message { event_type, .. } => Some(event_type),
            AnthropicEvent::Skipped => None,
        }
    }

    pub fn payload(&self) -> Option<&serde_json::Value> {
        match self {
            AnthropicEvent::Message { payload, .. } => Some(payload),
            AnthropicEvent::Skipped => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_handles_bom_comment_heartbeats_and_multiline_data() {
        let mut state = SseDecoderState::new();
        assert!(state.decode_line("\u{feff}event: message_start").is_none());
        assert_eq!(
            state.decode_line("").and_then(|e| e.event).as_deref(),
            Some("message_start")
        );
        assert!(state.decode_line(": heartbeat").is_none());
        assert!(state.decode_line("data: line1").is_none());
        assert!(state.decode_line("data: line2").is_none());
        let event = state.decode_line("").unwrap();
        assert_eq!(event.data, "line1\nline2");
    }

    fn idle_test_stream() -> (tokio::sync::mpsc::Sender<Bytes>, SseEventStream) {
        let (sender, receiver) = tokio::sync::mpsc::channel::<Bytes>(8);
        let chunks = futures::stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|chunk| (Ok(chunk), receiver))
        })
        .boxed();
        let stream = SseEventStream {
            bytes_stream: chunks,
            state: SseDecoderState::new(),
            chunk: Bytes::new(),
            partial_line: Vec::new(),
            skip_lf: false,
            signal: CancellationToken::new(),
            idle_timeout: Some(std::time::Duration::from_secs(5)),
            last_bytes_at: tokio::time::Instant::now(),
            done: false,
        };
        (sender, stream)
    }

    #[tokio::test]
    async fn idle_timeout_is_retryable_and_names_stream_idle_timeout() {
        let (sender, mut stream) = idle_test_stream();
        stream.idle_timeout = Some(std::time::Duration::from_millis(50));
        let error = stream.next_event().await.unwrap_err();
        let text = error.to_string();
        assert!(text.contains("stream idle timeout"), "{text}");
        assert_eq!(AiError::sse_body_retryability(&text), Some(true));
        drop(sender);
    }

    #[tokio::test]
    async fn cancelling_the_signal_aborts_pending_read() {
        let (_sender, mut stream) = idle_test_stream();
        let signal = stream.signal.clone();
        let task = tokio::spawn(async move {
            signal.cancel();
            stream.next_event().await.unwrap_err()
        });
        let error = task.await.unwrap();
        assert!(error.is_abort());
    }

    #[tokio::test]
    async fn decoder_reassembles_lines_split_across_chunks() {
        let (sender, mut stream) = idle_test_stream();
        sender
            .send(Bytes::from_static(b"event: message_start\ndata: {\"type\""))
            .await
            .unwrap();
        sender
            .send(Bytes::from_static(b":\"message_start\"}\n\n"))
            .await
            .unwrap();
        drop(sender);
        let event = stream.next_event().await.unwrap().unwrap();
        assert_eq!(event.event.as_deref(), Some("message_start"));
        assert_eq!(event.data, r#"{"type":"message_start"}"#);
        assert!(stream.next_event().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn drop_consumer_cancels_producer() {
        let (prod, stream) = crate::llm::event_stream::create_assistant_message_event_stream();
        let child = prod.cancellation_token();
        drop(stream);
        assert!(child.is_cancelled());
    }
}
