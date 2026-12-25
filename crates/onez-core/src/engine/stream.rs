//! Opening a provider stream through a borrowed asynchronous factory, aware of cancellation.

use std::sync::Arc;

use futures::future::BoxFuture;
use crate::llm::event_stream::create_assistant_message_event_stream;
use crate::llm::provider::SimpleStreamOptions;
use crate::llm::types::{AssistantMessage, AssistantMessageEvent, Context, ErrorReason, StopReason};
use crate::llm::{AssistantMessageEventStream, Model};

/// Asynchronous provider opening. The future may borrow model/context/options until it returns
/// the stream; the returned stream must not retain those borrows.
///
/// Factories must encode failures as terminal `Error` events and propagate `options.signal` to
/// any work they spawn.
pub type AsyncStreamFn = Arc<
    dyn for<'a> Fn(
            &'a Model,
            &'a Context,
            &'a SimpleStreamOptions,
        ) -> BoxFuture<'a, AssistantMessageEventStream>
        + Send
        + Sync,
>;

/// Constructs a borrowed asynchronous factory.
pub fn async_stream_fn<F>(factory: F) -> AsyncStreamFn
where
    F: for<'a> Fn(
            &'a Model,
            &'a Context,
            &'a SimpleStreamOptions,
        ) -> BoxFuture<'a, AssistantMessageEventStream>
        + Send
        + Sync
        + 'static,
{
    Arc::new(factory)
}

/// Opens the provider stream for one request.
///
/// A cancellation before or during opening yields a synthetic aborted terminal stream without
/// calling the factory, so no provider work starts for a cancelled run.
pub(crate) async fn open_stream(
    stream_fn: &AsyncStreamFn,
    model: &Model,
    context: &Context,
    options: &SimpleStreamOptions,
) -> AssistantMessageEventStream {
    tokio::select! {
        biased;
        _ = options.signal.cancelled() => {
            let (mut producer, stream) = create_assistant_message_event_stream();
            let message = AssistantMessage::terminal(
                model.api.clone(),
                &model.provider,
                &model.id,
                StopReason::Aborted,
                "Operation aborted",
                crate::util::now_ms(),
            );
            producer
                .push(AssistantMessageEvent::Error {
                    reason: ErrorReason::Aborted,
                    error: message,
                })
                .await;
            stream
        }
        stream = async { stream_fn(model, context, options).await } => stream,
    }
}
