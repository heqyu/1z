//! 单生产者单消费者（SPSC）的助手消息事件流。
//!
//! 普通事件受数量上限与已计载荷预算约束，终态事件走独立槽位。消费者提前 drop 流时，
//! 与之绑定的子取消令牌立即取消，生产者随之停止读取上游连接。

use crate::llm::types::{AssistantMessage, AssistantMessageEvent};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

/// 默认普通事件队列容量。
pub const DEFAULT_EVENT_CAPACITY: usize = 64;
/// 默认普通事件载荷预算（字节）。
pub const DEFAULT_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

struct QueuedEvent {
    event: AssistantMessageEvent,
    _payload: OwnedSemaphorePermit,
}

/// 消费者端：按序读取普通事件，再读取独立发布的终态事件。
pub struct AssistantMessageEventStream {
    rx: mpsc::Receiver<QueuedEvent>,
    terminal_rx: Option<oneshot::Receiver<AssistantMessageEvent>>,
    result_rx: Option<oneshot::Receiver<AssistantMessage>>,
    cancellation: CancellationToken,
    done: bool,
}

impl AssistantMessageEventStream {
    /// 依次接收普通事件，随后是终态事件。
    pub async fn next(&mut self) -> Option<AssistantMessageEvent> {
        if self.done {
            return None;
        }
        if let Some(event) = self.rx.recv().await {
            return Some(event.event);
        }
        let terminal = self.terminal_rx.as_mut()?.await.ok();
        self.done = true;
        terminal
    }

    /// 丢弃中间事件，等待生产者完成并取出终态消息。
    pub async fn result(mut self) -> Result<AssistantMessage, RecvError> {
        let mut result = self.result_rx.take().ok_or(RecvError)?;
        loop {
            tokio::select! {
                biased;
                message = &mut result => return message.map_err(|_| RecvError),
                event = self.rx.recv() => {
                    if event.is_none() { return result.await.map_err(|_| RecvError); }
                }
            }
        }
    }
}

impl Drop for AssistantMessageEventStream {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

/// 生产者未发出终态事件就结束。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecvError;
impl std::fmt::Display for RecvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "assistant-message event stream ended without a terminal Done/Error event"
        )
    }
}
impl std::error::Error for RecvError {}

/// 生产者端：外部只见 `push` 与取消令牌，普通事件写入有界队列，终态事件写独立槽位。
pub struct AssistantMessageEventStreamProducer {
    tx: Option<mpsc::Sender<QueuedEvent>>,
    terminal_tx: Option<oneshot::Sender<AssistantMessageEvent>>,
    result_tx: Option<oneshot::Sender<AssistantMessage>>,
    payload: Arc<Semaphore>,
    payload_bytes: usize,
    cancellation: CancellationToken,
    committed: Option<Arc<AssistantMessage>>,
    done: bool,
}

impl AssistantMessageEventStreamProducer {
    /// 与流绑定的子取消令牌，供上游读取与其他生产工作使用。
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    /// 最后一次成功入队的快照；在容量等待期间被取消的事件不会提交。
    pub fn committed_message(&self) -> Option<&AssistantMessage> {
        self.committed.as_deref()
    }

    /// 提交消息元数据，同时保留上一次已入队的内容。
    pub fn commit_metadata(&mut self, message: &AssistantMessage) {
        if self.cancellation.is_cancelled() {
            return;
        }
        if let Some(previous) = self.committed.as_deref() {
            if previous.api == message.api
                && previous.provider == message.provider
                && previous.model == message.model
                && previous.response_model == message.response_model
                && previous.response_id == message.response_id
                && previous.usage == message.usage
                && previous.stop_reason == message.stop_reason
                && previous.error_message == message.error_message
                && previous.raw_stop_reason == message.raw_stop_reason
                && previous.end_turn == message.end_turn
                && previous.timestamp == message.timestamp
            {
                return;
            }
        }
        self.committed = Some(Arc::new(AssistantMessage {
            role: message.role,
            content: self
                .committed
                .as_ref()
                .map(|previous| previous.content.clone())
                .unwrap_or_default(),
            api: message.api.clone(),
            provider: message.provider.clone(),
            model: message.model.clone(),
            response_model: message.response_model.clone(),
            response_id: message.response_id.clone(),
            usage: message.usage.clone(),
            stop_reason: message.stop_reason,
            error_message: message.error_message.clone(),
            raw_stop_reason: message.raw_stop_reason.clone(),
            end_turn: message.end_turn,
            timestamp: message.timestamp,
        }));
    }

    /// 压入一个事件。普通事件等待容量与载荷预算；终态事件绕过两者且以第一个终态为准。
    /// 返回 `false` 表示已取消或消费者已关闭；终态之后的所有 push 都是空操作。
    pub async fn push(&mut self, mut event: AssistantMessageEvent) -> bool {
        if self.done {
            return true;
        }
        if event.is_terminal() {
            self.done = true;
            // 映射器状态可能包含尚未成功入队的事件；取消结果只包含已入队内容。
            if self.cancellation.is_cancelled() {
                let source = event.partial();
                let mut error = self.committed.as_deref().cloned().unwrap_or_else(|| {
                    AssistantMessage::empty(
                        source.api.clone(),
                        source.provider.clone(),
                        source.model.clone(),
                        source.timestamp,
                    )
                });
                error.stop_reason = crate::llm::types::StopReason::Aborted;
                error.error_message = Some(match &event {
                    AssistantMessageEvent::Error {
                        reason: crate::llm::types::ErrorReason::Aborted,
                        error,
                    } => error
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "Request aborted".into()),
                    _ => "Request aborted".into(),
                });
                event = AssistantMessageEvent::Error {
                    reason: crate::llm::types::ErrorReason::Aborted,
                    error,
                };
            }
            let message = event.partial().clone();
            if let Some(tx) = self.result_tx.take() {
                let _ = tx.send(message);
            }
            let delivered = self.terminal_tx.take().is_none_or(|tx| tx.send(event).is_ok());
            // 关闭普通队列，保证所有已入队事件都排在终态之前。
            self.tx.take();
            return delivered;
        }
        let Some(tx) = self.tx.as_ref() else {
            return true;
        };
        let weight = event
            .accounted_payload_bytes()
            .max(1)
            .min(self.payload_bytes) as u32;
        tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => false,
            _ = tx.closed() => false,
            permit = self.payload.clone().acquire_many_owned(weight) => {
                let payload = permit.expect("payload semaphore remains open");
                tokio::select! {
                    biased;
                    _ = self.cancellation.cancelled() => false,
                    permit = tx.reserve() => {
                        let Ok(permit) = permit else { return false; };
                        self.committed = Some(match &event {
                            AssistantMessageEvent::Start { partial }
                            | AssistantMessageEvent::TextStart { partial, .. }
                            | AssistantMessageEvent::TextDelta { partial, .. }
                            | AssistantMessageEvent::TextEnd { partial, .. }
                            | AssistantMessageEvent::ThinkingStart { partial, .. }
                            | AssistantMessageEvent::ThinkingDelta { partial, .. }
                            | AssistantMessageEvent::ThinkingEnd { partial, .. }
                            | AssistantMessageEvent::ToolCallStart { partial, .. }
                            | AssistantMessageEvent::ToolCallDelta { partial, .. }
                            | AssistantMessageEvent::ToolCallEnd { partial, .. } => partial.clone(),
                            _ => unreachable!("terminals bypass ordinary queue"),
                        });
                        permit.send(QueuedEvent { event, _payload: payload });
                        true
                    }
                }
            }
        }
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    pub fn close(self) {
        drop(self);
    }
}

/// 创建默认限额的事件流。
pub fn create_assistant_message_event_stream() -> (
    AssistantMessageEventStreamProducer,
    AssistantMessageEventStream,
) {
    create_assistant_message_event_stream_with_limits(
        DEFAULT_EVENT_CAPACITY,
        DEFAULT_PAYLOAD_BYTES,
        &CancellationToken::new(),
    )
}

/// 限额只作用于普通事件。流持有 `parent` 的子令牌：drop 消费端会停止生产者，
/// 而不会取消调用方自己的令牌。
pub fn create_assistant_message_event_stream_with_limits(
    capacity: usize,
    payload_bytes: usize,
    parent: &CancellationToken,
) -> (
    AssistantMessageEventStreamProducer,
    AssistantMessageEventStream,
) {
    assert!(capacity > 0 && payload_bytes > 0 && payload_bytes <= u32::MAX as usize);
    let (tx, rx) = mpsc::channel(capacity);
    let (terminal_tx, terminal_rx) = oneshot::channel();
    let (result_tx, result_rx) = oneshot::channel();
    let cancellation = parent.child_token();
    (
        AssistantMessageEventStreamProducer {
            tx: Some(tx),
            terminal_tx: Some(terminal_tx),
            result_tx: Some(result_tx),
            payload: Arc::new(Semaphore::new(payload_bytes)),
            payload_bytes,
            cancellation: cancellation.clone(),
            committed: None,
            done: false,
        },
        AssistantMessageEventStream {
            rx,
            terminal_rx: Some(terminal_rx),
            result_rx: Some(result_rx),
            cancellation,
            done: false,
        },
    )
}

/// 使用默认限额，并继承调用方的取消令牌。
pub fn create_assistant_message_event_stream_with_cancellation(
    parent: &CancellationToken,
) -> (
    AssistantMessageEventStreamProducer,
    AssistantMessageEventStream,
) {
    create_assistant_message_event_stream_with_limits(
        DEFAULT_EVENT_CAPACITY,
        DEFAULT_PAYLOAD_BYTES,
        parent,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::{Api, DoneReason, ErrorReason, StopReason};
    use std::sync::Arc;

    fn empty_partial() -> Arc<AssistantMessage> {
        Arc::new(AssistantMessage::empty(Api::Faux, "faux", "faux", 0))
    }

    fn text_event(text: &str) -> AssistantMessageEvent {
        let mut message = (*empty_partial()).clone();
        message.content.push(crate::llm::types::Content::text(text));
        AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: text.into(),
            partial: Arc::new(message),
        }
    }

    fn done_event() -> AssistantMessageEvent {
        AssistantMessageEvent::Done {
            reason: DoneReason::Stop,
            message: (*empty_partial()).clone(),
        }
    }

    #[tokio::test]
    async fn drain_deltas_then_done() {
        let (mut prod, mut stream) = create_assistant_message_event_stream();
        let partial = empty_partial();
        prod.push(AssistantMessageEvent::Start {
            partial: partial.clone(),
        })
        .await;
        prod.push(AssistantMessageEvent::TextStart {
            content_index: 0,
            partial: partial.clone(),
        })
        .await;
        prod.push(AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: "hi".into(),
            partial: partial.clone(),
        })
        .await;
        prod.push(AssistantMessageEvent::TextEnd {
            content_index: 0,
            content: "hi".into(),
            partial: partial.clone(),
        })
        .await;
        let mut final_msg = (*partial).clone();
        final_msg.stop_reason = StopReason::Stop;
        prod.push(AssistantMessageEvent::Done {
            reason: DoneReason::Stop,
            message: final_msg.clone(),
        })
        .await;

        let mut tags = Vec::new();
        while let Some(ev) = stream.next().await {
            tags.push(ev.type_tag());
        }
        assert_eq!(
            tags,
            vec!["start", "text_start", "text_delta", "text_end", "done"]
        );
        let result = stream.result().await.unwrap();
        assert_eq!(result.stop_reason, StopReason::Stop);
    }

    #[tokio::test]
    async fn error_path_resolves_to_error_message() {
        let (mut prod, stream) = create_assistant_message_event_stream();
        let err_msg = AssistantMessage::terminal(
            Api::Faux,
            "faux",
            "faux",
            StopReason::Aborted,
            "cancelled",
            0,
        );
        prod.push(AssistantMessageEvent::Error {
            reason: ErrorReason::Aborted,
            error: err_msg.clone(),
        })
        .await;
        let result = stream.result().await.unwrap();
        assert_eq!(result.stop_reason, StopReason::Aborted);
        assert_eq!(result.error_message.as_deref(), Some("cancelled"));
    }

    #[tokio::test]
    async fn push_after_terminal_is_noop() {
        let (mut prod, mut stream) = create_assistant_message_event_stream();
        let msg = AssistantMessage::terminal(Api::Faux, "faux", "faux", StopReason::Stop, "", 0);
        prod.push(AssistantMessageEvent::Done {
            reason: DoneReason::Stop,
            message: msg,
        })
        .await;
        prod.push(AssistantMessageEvent::Start {
            partial: empty_partial(),
        })
        .await;
        let first = stream.next().await.unwrap();
        assert!(first.is_terminal());
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn drop_consumer_cancels_child_and_releases_waiter() {
        let parent = CancellationToken::new();
        let (mut prod, stream) =
            create_assistant_message_event_stream_with_limits(1, DEFAULT_PAYLOAD_BYTES, &parent);
        let child = prod.cancellation_token();
        prod.push(text_event("queued")).await;
        let blocked = Box::pin(prod.push(text_event("blocked")));
        drop(stream);
        assert!(child.is_cancelled());
        assert!(!parent.is_cancelled());
        assert!(!blocked.await);
    }

    #[tokio::test]
    async fn cancellation_before_first_event_keeps_result_empty() {
        let parent = CancellationToken::new();
        let (mut prod, stream) =
            create_assistant_message_event_stream_with_limits(1, 1, &parent);
        parent.cancel();
        assert!(!prod.push(text_event("never queued")).await);
        prod.push(AssistantMessageEvent::Done {
            reason: DoneReason::Stop,
            message: text_event("never queued").partial().clone(),
        })
        .await;
        let result = stream.result().await.unwrap();
        assert!(result.content.is_empty());
        assert_eq!(result.stop_reason, StopReason::Aborted);
    }

    #[tokio::test]
    async fn result_only_drains_a_saturated_producer() {
        let (mut prod, stream) =
            create_assistant_message_event_stream_with_limits(1, 1, &CancellationToken::new());
        let producer = tokio::spawn(async move {
            for index in 0..100 {
                assert!(prod.push(text_event(&index.to_string())).await);
            }
            assert!(prod.push(done_event()).await);
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), stream.result())
            .await
            .unwrap()
            .unwrap();
        producer.await.unwrap();
    }

    #[tokio::test]
    async fn first_terminal_wins_result_and_event() {
        let (mut prod, mut stream) = create_assistant_message_event_stream();
        prod.push(done_event()).await;
        prod.push(AssistantMessageEvent::Error {
            reason: ErrorReason::Error,
            error: AssistantMessage::terminal(Api::Faux, "faux", "faux", StopReason::Error, "late", 0),
        })
        .await;
        assert!(matches!(
            stream.next().await,
            Some(AssistantMessageEvent::Done { .. })
        ));
        assert!(stream.result().await.unwrap().error_message.is_none());
    }
}
