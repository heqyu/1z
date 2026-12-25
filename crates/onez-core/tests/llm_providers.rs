//! 本地 mock HTTP/SSE 服务的全链路集成测试：真实 reqwest 网络栈、请求构型、
//! SSE 解码、映射终态与提前 drop 取消。

use std::net::SocketAddr;
use std::time::Duration;

use onez_core::llm::providers::anthropic::AnthropicProvider;
use onez_core::llm::providers::openai_completions::OpenAiCompletionsProvider;
use onez_core::llm::providers::openai_responses::OpenAiResponsesProvider;
use onez_core::llm::types::{
    Api, AssistantMessageEvent, Content, Context, ErrorReason, Message, StopReason, UserMessage,
};
use onez_core::llm::{Model, Provider, SimpleStreamOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// 捕获到的请求：请求行、请求头与请求体。
#[derive(Debug, Clone)]
struct CapturedRequest {
    head: String,
    body: String,
}

fn parse_captured(raw: Vec<u8>) -> CapturedRequest {
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    CapturedRequest {
        head: head.to_string(),
        body: body.to_string(),
    }
}

/// 起一个只接受一次连接的 mock 服务，返回地址、捕获通道与关闭句柄。
async fn start_mock(
    handler: impl FnOnce(CapturedRequest) -> Vec<u8> + Send + 'static,
) -> (SocketAddr, mpsc::Receiver<CapturedRequest>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel(1);
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = socket.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                // 继续读取按 Content-Length 声明的请求体。
                let head_end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if raw.len() >= head_end + length {
                    break;
                }
            }
        }
        let captured = parse_captured(raw);
        let _ = tx.send(captured.clone()).await;
        let response = handler(captured);
        let _ = socket.write_all(&response).await;
        let _ = socket.shutdown().await;
    });
    (addr, rx, task)
}

fn sse_response(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn json_response(status: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

async fn collect(stream: &mut onez_core::llm::AssistantMessageEventStream) -> Vec<AssistantMessageEvent> {
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event);
    }
    events
}

fn user_ctx() -> Context {
    Context {
        system_prompt: Some("你是一个测试助手".into()),
        messages: vec![Message::User(UserMessage::new("你好", 0))],
        tools: Vec::new(),
    }
}

#[tokio::test]
async fn anthropic_streams_thinking_text_and_tool_use_over_mock_http() {
    let sse_body = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-test\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"先读文件\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig-1\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"好的\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read\",\"input\":{}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"a.txt\\\"}\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":9}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );
    let (addr, mut captured, server) = start_mock(move |_| sse_response(sse_body)).await;
    let mut model = Model::new(
        "claude-test",
        "Claude Test",
        Api::AnthropicMessages,
        "anthropic",
        format!("http://{addr}"),
    );
    model.reasoning = true;
    model.context_window = 200_000;
    model.max_tokens = 4096;
    let provider = AnthropicProvider::with_models_without_env_api_key(
        Some("sk-test".into()),
        http_client(),
        vec![model.clone()],
    );
    let opts = SimpleStreamOptions {
        reasoning: Some(onez_core::llm::ThinkingLevel::High),
        ..Default::default()
    };
    let mut stream = provider.stream_simple(&model, &user_ctx(), &opts).await;
    let events = collect(&mut stream).await;
    assert!(matches!(events.last(), Some(AssistantMessageEvent::Done { .. })));
    let final_message = events.last().unwrap().partial().clone();
    assert_eq!(final_message.stop_reason, StopReason::ToolUse);
    assert_eq!(final_message.response_id.as_deref(), Some("msg_1"));
    let thinking = final_message
        .content
        .iter()
        .find_map(|c| match c {
            Content::Thinking(t) => Some(t),
            _ => None,
        })
        .unwrap();
    assert_eq!(thinking.thinking, "先读文件");
    assert_eq!(thinking.thinking_signature.as_deref(), Some("sig-1"));
    let call = final_message
        .content
        .iter()
        .find_map(|c| match c {
            Content::ToolCall(t) => Some(t),
            _ => None,
        })
        .unwrap();
    assert_eq!(call.arguments, serde_json::json!({"path": "a.txt"}));

    let request = captured.recv().await.unwrap();
    assert_eq!(header_value(&request.head, "anthropic-version"), Some("2023-06-01"));
    assert_eq!(header_value(&request.head, "x-api-key"), Some("sk-test"));
    assert!(request.head.contains("app.example") || request.head.contains("POST /v1/messages"));
    let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(body["stream"], serde_json::json!(true));
    assert!(body["thinking"].is_object());
    assert!(body.get("temperature").is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn anthropic_retries_retryable_status_then_succeeds() {
    let sse_body = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        // 第一次返回 429，第二次返回 SSE。
        let (mut first, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = first.read(&mut buf).await;
        let _ = first
            .write_all(&json_response("429 Too Many Requests", "{\"error\":\"slow\"}"))
            .await;
        let _ = first.shutdown().await;
        let (mut second, _) = listener.accept().await.unwrap();
        let _ = second.read(&mut buf).await;
        let _ = second.write_all(&sse_response(sse_body)).await;
        let _ = second.shutdown().await;
    });
    let model = Model::new(
        "claude-test",
        "Claude Test",
        Api::AnthropicMessages,
        "anthropic",
        format!("http://{addr}"),
    );
    let provider = AnthropicProvider::with_models_without_env_api_key(
        Some("sk-test".into()),
        http_client(),
        vec![model.clone()],
    );
    let opts = SimpleStreamOptions {
        max_retries: Some(1),
        max_retry_delay: Some(Duration::from_millis(10)),
        ..Default::default()
    };
    let mut stream = provider.stream_simple(&model, &user_ctx(), &opts).await;
    let events = collect(&mut stream).await;
    assert!(matches!(events.last(), Some(AssistantMessageEvent::Done { .. })));
    server.await.unwrap();
}

#[tokio::test]
async fn openai_completions_decodes_streaming_text_reasoning_and_tools() {
    let sse_body = concat!(
        "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-test\",\"choices\":[{\"delta\":{\"reasoning_content\":\"思考\"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-test\",\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-test\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a\\\"}\"}}]}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-test\",\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":5,\"prompt_tokens_details\":{\"cached_tokens\":4}}}\n\n",
        "data: [DONE]\n\n",
    );
    let (addr, mut captured, server) = start_mock(move |_| sse_response(sse_body)).await;
    let mut model = Model::new(
        "gpt-test",
        "GPT Test",
        Api::OpenaiCompletions,
        "openai",
        format!("http://{addr}/v1"),
    );
    model.reasoning = true;
    model.max_tokens = 1024;
    let provider = OpenAiCompletionsProvider::with_models_without_env_api_key(
        "test-provider",
        Some("sk-test".into()),
        http_client(),
        vec![model.clone()],
    );
    let mut stream = provider
        .stream_simple(&model, &user_ctx(), &SimpleStreamOptions::default())
        .await;
    let events = collect(&mut stream).await;
    assert!(matches!(events.last(), Some(AssistantMessageEvent::Done { .. })));
    let final_message = events.last().unwrap().partial().clone();
    assert_eq!(final_message.stop_reason, StopReason::ToolUse);
    assert_eq!(final_message.usage.input, 16);
    assert_eq!(final_message.usage.cache_read, 4);
    assert_eq!(final_message.usage.output, 5);
    assert!(final_message
        .content
        .iter()
        .any(|c| matches!(c, Content::Text(t) if t.text == "你好")));
    assert!(final_message
        .content
        .iter()
        .any(|c| matches!(c, Content::Thinking(t) if t.thinking == "思考")));
    assert!(final_message
        .content
        .iter()
        .any(|c| matches!(c, Content::ToolCall(t) if t.name == "read")));

    let request = captured.recv().await.unwrap();
    assert!(request.head.starts_with("POST /v1/chat/completions"));
    assert_eq!(header_value(&request.head, "authorization"), Some("Bearer sk-test"));
    let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(body["stream"], serde_json::json!(true));
    assert_eq!(body["stream_options"]["include_usage"], serde_json::json!(true));
    server.await.unwrap();
}

#[tokio::test]
async fn openai_responses_streams_reasoning_message_and_function_call() {
    let sse_body = concat!(
        "event: response.created\ndata: {\"type\":\"response.created\",\"sequence_number\":1,\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-test\"}}\n\n",
        "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"sequence_number\":2,\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\"}}\n\n",
        "event: response.reasoning_summary_text.delta\ndata: {\"type\":\"response.reasoning_summary_text.delta\",\"sequence_number\":3,\"output_index\":0,\"item_id\":\"rs_1\",\"delta\":\"推理\"}\n\n",
        "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"sequence_number\":4,\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"encrypted_content\":\"enc\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"推理\"}]}}\n\n",
        "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"sequence_number\":5,\"output_index\":1,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"phase\":\"final_answer\"}}\n\n",
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"sequence_number\":6,\"output_index\":1,\"item_id\":\"msg_1\",\"delta\":\"答\"}\n\n",
        "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"sequence_number\":7,\"output_index\":1,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"phase\":\"final_answer\",\"content\":[{\"type\":\"output_text\",\"text\":\"答\"}]}}\n\n",
        "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"sequence_number\":8,\"output_index\":2,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"read\",\"arguments\":\"\"}}\n\n",
        "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"sequence_number\":9,\"output_index\":2,\"item_id\":\"fc_1\",\"delta\":\"{\\\"path\\\":\\\"a\\\"}\"}\n\n",
        "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"sequence_number\":10,\"output_index\":2,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a\\\"}\"}}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"sequence_number\":11,\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":30,\"output_tokens\":8,\"input_tokens_details\":{\"cached_tokens\":10}}}}\n\n",
    );
    let (addr, mut captured, server) = start_mock(move |_| sse_response(sse_body)).await;
    let model = Model::new(
        "gpt-test",
        "GPT Test",
        Api::OpenaiResponses,
        "openai",
        format!("http://{addr}/v1"),
    );
    let provider = OpenAiResponsesProvider::with_models_without_env_api_key(
        "test-provider",
        Some("sk-test".into()),
        http_client(),
        vec![model.clone()],
    );
    let mut stream = provider
        .stream_simple(&model, &user_ctx(), &SimpleStreamOptions::default())
        .await;
    let events = collect(&mut stream).await;
    assert!(matches!(events.last(), Some(AssistantMessageEvent::Done { .. })));
    let final_message = events.last().unwrap().partial().clone();
    assert_eq!(final_message.stop_reason, StopReason::ToolUse);
    assert_eq!(final_message.response_id.as_deref(), Some("resp_1"));
    assert_eq!(final_message.usage.cache_read, 10);
    let thinking = final_message
        .content
        .iter()
        .find_map(|c| match c {
            Content::Thinking(t) => Some(t),
            _ => None,
        })
        .unwrap();
    assert_eq!(thinking.thinking, "推理");
    assert!(thinking.thinking_signature.as_deref().unwrap().contains("\"type\":\"reasoning\""));
    let call = final_message
        .content
        .iter()
        .find_map(|c| match c {
            Content::ToolCall(t) => Some(t),
            _ => None,
        })
        .unwrap();
    assert_eq!(call.id, "call_1|fc_1");

    let request = captured.recv().await.unwrap();
    assert!(request.head.starts_with("POST /v1/responses"));
    let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(body["stream"], serde_json::json!(true));
    assert_eq!(body["store"], serde_json::json!(false));
    assert_eq!(body["instructions"], serde_json::json!("你是一个测试助手"));
    server.await.unwrap();
}

#[tokio::test]
async fn codex_responses_uses_backend_path_and_extra_headers() {
    let sse_body = concat!(
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_c\",\"model\":\"codex\"}}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_c\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
    );
    let (addr, mut captured, server) = start_mock(move |_| sse_response(sse_body)).await;
    let model = Model::new(
        "codex",
        "Codex",
        Api::OpenaiCodexResponses,
        "openai",
        format!("http://{addr}/backend-api/codex"),
    );
    let provider = OpenAiResponsesProvider::with_models_without_env_api_key(
        "test-provider",
        Some("sk-test".into()),
        http_client(),
        vec![model.clone()],
    );
    let mut stream = provider
        .stream_simple(&model, &user_ctx(), &SimpleStreamOptions::default())
        .await;
    let events = collect(&mut stream).await;
    assert!(matches!(events.last(), Some(AssistantMessageEvent::Done { .. })));

    let request = captured.recv().await.unwrap();
    assert!(request
        .head
        .starts_with("POST /backend-api/codex/responses"));
    assert_eq!(header_value(&request.head, "originator"), Some("codex_cli_rs"));
    assert_eq!(
        header_value(&request.head, "openai-beta"),
        Some("responses=experimental")
    );
    let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(
        body["include"],
        serde_json::json!(["reasoning.encrypted_content"])
    );
    server.await.unwrap();
}

#[tokio::test]
async fn dropping_the_stream_cancels_the_in_flight_request() {
    // 服务端立即发回 200 与响应头，但迟迟不发正文；消费者提前 drop。
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = socket.read(&mut buf).await;
        let _ = socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: keep-alive\r\n\r\n",
            )
            .await;
        let _ = socket.read(&mut buf).await;
    });
    let model = Model::new(
        "claude-test",
        "Claude Test",
        Api::AnthropicMessages,
        "anthropic",
        format!("http://{addr}"),
    );
    let provider = AnthropicProvider::with_models_without_env_api_key(
        Some("sk-test".into()),
        http_client(),
        vec![model.clone()],
    );
    let mut stream = provider
        .stream_simple(&model, &user_ctx(), &SimpleStreamOptions::default())
        .await;
    // 后台请求在超过空闲超时前必然被取消，而不是永久挂住。
    let result = tokio::time::timeout(Duration::from_millis(150), async {
        let _ = stream.next().await;
    })
    .await;
    assert!(result.is_err(), "stream must stay pending while body is silent");
    drop(stream);
    server.abort();
}

#[tokio::test]
async fn http_error_status_and_body_surface_as_error_terminal() {
    let (addr, _captured, server) = start_mock(move |_| {
        json_response("400 Bad Request", "{\"error\":\"invalid request\"}")
    })
    .await;
    let model = Model::new(
        "claude-test",
        "Claude Test",
        Api::AnthropicMessages,
        "anthropic",
        format!("http://{addr}"),
    );
    let provider = AnthropicProvider::with_models_without_env_api_key(
        Some("sk-test".into()),
        http_client(),
        vec![model.clone()],
    );
    let mut stream = provider
        .stream_simple(&model, &user_ctx(), &SimpleStreamOptions::default())
        .await;
    let events = collect(&mut stream).await;
    let last = events.last().unwrap();
    assert!(matches!(
        last,
        AssistantMessageEvent::Error {
            reason: ErrorReason::Error,
            ..
        }
    ));
    assert!(last
        .partial()
        .error_message
        .as_deref()
        .unwrap()
        .contains("http error 400"));
    server.await.unwrap();
}
