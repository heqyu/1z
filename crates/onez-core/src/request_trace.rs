//! Gateway request identity headers: every model request carries a conversation id shared by
//! the whole session and a request id shared by every model call of one user turn, so the
//! token dashboard can aggregate an agent loop into a single record.

use std::collections::BTreeMap;

use crate::llm::provider::{set_http_header, SimpleStreamOptions};

/// Session-level identifier shared by all turns of one conversation.
pub const CONVERSATION_ID_HEADER: &str = "X-Conversation-ID";
/// Turn-level identifier shared by all model calls (including tool loops) of one user turn.
pub const CONVERSATION_REQUEST_ID_HEADER: &str = "X-Conversation-Request-ID";
/// Per-call identifier for a single model reply.
pub const CONVERSATION_MESSAGE_ID_HEADER: &str = "X-Conversation-Message-ID";
/// TokenLink equivalent of the turn-level identifier.
pub const QA_ID_HEADER: &str = "X-QA-Id";
/// TokenLink session identifier; also used as the gateway cache-affinity key.
pub const SESSION_ID_HEADER: &str = "X-Session-Id";
/// Per-call identifier for link tracing.
pub const MODEL_REQUEST_ID_HEADER: &str = "X-Model-Request-Id";
/// Per-call request trace id.
pub const REQUEST_TRACE_ID_HEADER: &str = "X-Request-Trace-Id";
/// Model id echoed in the gateway headers.
pub const MODEL_ID_HEADER: &str = "X-Model-ID";

/// Generates a fresh identifier for one model request or one turn.
pub fn new_request_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Adds the conversation, turn and per-call identity headers to `opts`, overriding any
/// existing values case-insensitively.
pub fn apply_request_headers(
    opts: &mut SimpleStreamOptions,
    session_id: &str,
    request_id: &str,
    model_id: &str,
) {
    let headers = opts.headers.get_or_insert_with(BTreeMap::new);
    let pairs = [
        (CONVERSATION_ID_HEADER, session_id.to_owned()),
        (CONVERSATION_REQUEST_ID_HEADER, request_id.to_owned()),
        (CONVERSATION_MESSAGE_ID_HEADER, new_request_id()),
        (QA_ID_HEADER, request_id.to_owned()),
        (SESSION_ID_HEADER, session_id.to_owned()),
        (MODEL_REQUEST_ID_HEADER, new_request_id()),
        (REQUEST_TRACE_ID_HEADER, uuid::Uuid::new_v4().to_string()),
        (MODEL_ID_HEADER, model_id.to_owned()),
    ];
    for (name, value) in pairs {
        if value.is_empty() {
            continue;
        }
        set_http_header(headers, name, Some(&value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_headers_share_conversation_and_request_ids_across_calls() {
        let mut first = SimpleStreamOptions::default();
        apply_request_headers(&mut first, "s-conv", "req-turn", "hy4-flash");
        let mut second = SimpleStreamOptions::default();
        apply_request_headers(&mut second, "s-conv", "req-turn", "hy4-flash");
        let first_headers = first.headers.unwrap();
        let second_headers = second.headers.unwrap();

        for headers in [&first_headers, &second_headers] {
            assert_eq!(
                headers.get(CONVERSATION_ID_HEADER).map(String::as_str),
                Some("s-conv")
            );
            assert_eq!(
                headers.get(SESSION_ID_HEADER).map(String::as_str),
                Some("s-conv")
            );
            assert_eq!(
                headers
                    .get(CONVERSATION_REQUEST_ID_HEADER)
                    .map(String::as_str),
                Some("req-turn")
            );
            assert_eq!(headers.get(QA_ID_HEADER).map(String::as_str), Some("req-turn"));
            assert_eq!(
                headers.get(MODEL_ID_HEADER).map(String::as_str),
                Some("hy4-flash")
            );
        }
        assert_ne!(
            first_headers.get(CONVERSATION_MESSAGE_ID_HEADER),
            second_headers.get(CONVERSATION_MESSAGE_ID_HEADER)
        );
        assert_ne!(
            first_headers.get(MODEL_REQUEST_ID_HEADER),
            second_headers.get(MODEL_REQUEST_ID_HEADER)
        );
        assert_ne!(
            first_headers.get(REQUEST_TRACE_ID_HEADER),
            second_headers.get(REQUEST_TRACE_ID_HEADER)
        );
    }

    #[test]
    fn apply_request_headers_keeps_unrelated_headers() {
        let mut opts = SimpleStreamOptions {
            headers: Some(BTreeMap::from([(
                "X-Custom".to_string(),
                "value".to_string(),
            )])),
            ..SimpleStreamOptions::default()
        };
        apply_request_headers(&mut opts, "s-conv", "req-turn", "m");
        let headers = opts.headers.unwrap();
        assert_eq!(headers.get("X-Custom").map(String::as_str), Some("value"));
    }
}