//! HTTP-level provider tests against a local mock server (no real network).

use codeforme_core::{ChatRequest, Message, Provider, ProviderError, StopReason, StreamEvent};
use codeforme_providers::anthropic::{API_VERSION, BETA_SERVER_SIDE_FALLBACK};
use codeforme_providers::{
    AnthropicConfig, AnthropicProvider, OpenAiCompatConfig, OpenAiCompatProvider, RetryPolicy,
};
use futures::StreamExt;
use std::time::Duration;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ANTHROPIC_SSE: &str = concat!(
    "event: message_start\n",
    "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":4,\"output_tokens\":1}}}\n\n",
    "event: content_block_start\n",
    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    "event: content_block_delta\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
    "event: message_delta\n",
    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
    "event: message_stop\n",
    "data: {\"type\":\"message_stop\"}\n\n",
);

const OPENAI_SSE: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"hey\"},\"finish_reason\":null}]}\n\n",
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\n",
    "data: [DONE]\n\n",
);

fn request() -> ChatRequest {
    ChatRequest {
        model: "m".into(),
        system: "s".into(),
        messages: vec![Message::user_text("hi")],
        tools: vec![],
        max_tokens: Some(100),
        hints: Default::default(),
    }
}

fn fast_retry(max_retries: u32) -> RetryPolicy {
    RetryPolicy {
        max_retries,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(5),
    }
}

fn sse(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

async fn collect(p: &dyn Provider) -> Result<Vec<StreamEvent>, ProviderError> {
    let mut s = p.stream(request()).await?;
    let mut out = Vec::new();
    while let Some(ev) = s.next().await {
        out.push(ev?);
    }
    Ok(out)
}

fn anthropic(server: &MockServer, retries: u32) -> AnthropicProvider {
    AnthropicProvider::new(AnthropicConfig {
        base_url: server.uri(),
        api_key: Some("sk-test".into()),
        retry: fast_retry(retries),
        ..Default::default()
    })
    .unwrap()
}

#[tokio::test]
async fn anthropic_sends_required_headers_and_retries_429() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "0")
                .set_body_string(r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#),
        )
        .up_to_n_times(2)
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "sk-test"))
        .and(header("anthropic-version", API_VERSION))
        .and(header("anthropic-beta", BETA_SERVER_SIDE_FALLBACK))
        .and(header("content-type", "application/json"))
        .and(body_partial_json(
            serde_json::json!({"stream": true, "fallbacks": "default"}),
        ))
        .respond_with(sse(ANTHROPIC_SSE))
        .expect(1)
        .mount(&server)
        .await;

    let events = collect(&anthropic(&server, 4)).await.unwrap();
    assert!(events.contains(&StreamEvent::TextDelta("hello".into())));
    assert_eq!(
        events.last(),
        Some(&StreamEvent::Stop {
            reason: StopReason::EndTurn
        })
    );
}

#[tokio::test]
async fn retries_are_bounded_and_client_errors_not_retried() {
    // (status, retries allowed, expected request count)
    for (status, retries, expected) in [
        (529_u16, 2_u32, 3_u64),
        (408, 1, 2),
        (500, 1, 2),
        (400, 5, 1),
        (401, 5, 1),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status).set_body_string(r#"{"error":{"message":"nope"}}"#),
            )
            .expect(expected)
            .mount(&server)
            .await;
        let err = collect(&anthropic(&server, retries))
            .await
            .expect_err("should fail");
        assert!(
            matches!(&err, ProviderError::Api { status: s, message } if *s == status && message == "nope"),
            "{err}"
        );
        server.verify().await;
    }
}

#[tokio::test]
async fn fallback_can_be_disabled() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|req: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            assert!(body.get("fallbacks").is_none());
            assert!(!req.headers.contains_key("anthropic-beta"));
            sse(ANTHROPIC_SSE)
        })
        .expect(1)
        .mount(&server)
        .await;
    let p = AnthropicProvider::new(AnthropicConfig {
        base_url: server.uri(),
        api_key: Some("k".into()),
        server_side_fallback: false,
        ..Default::default()
    })
    .unwrap();
    collect(&p).await.unwrap();
}

#[tokio::test]
async fn openai_compat_streams_with_bearer_and_retries() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer sk-o"))
        .and(body_partial_json(
            serde_json::json!({"stream_options": {"include_usage": true}}),
        ))
        .respond_with(sse(OPENAI_SSE))
        .expect(1)
        .mount(&server)
        .await;
    let mut cfg = OpenAiCompatConfig::custom("local", format!("{}/v1/", server.uri()));
    cfg.api_key = Some("sk-o".into());
    cfg.retry = fast_retry(3);
    let events = collect(&OpenAiCompatProvider::new(cfg).unwrap())
        .await
        .unwrap();
    assert!(events.contains(&StreamEvent::TextDelta("hey".into())));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, StreamEvent::Usage(u) if u.input == 5 && u.output == 2))
    );
    assert_eq!(
        events.last(),
        Some(&StreamEvent::Stop {
            reason: StopReason::EndTurn
        })
    );
}

/// A stale keep-alive connection looks like this to the client: the server accepts the
/// connection and closes it without answering ("connection closed before message
/// completed", a hyper error with no io::Error source). It must be retried.
#[tokio::test]
async fn closed_connection_without_response_is_retried() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        // First connection: read the request, then hang up without a response.
        let (mut first, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = first.read(&mut buf);
        drop(first);
        // Second connection: answer properly.
        let (mut second, _) = listener.accept().unwrap();
        let _ = second.read(&mut buf);
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{OPENAI_SSE}",
            OPENAI_SSE.len()
        );
        second.write_all(response.as_bytes()).unwrap();
    });
    let mut cfg = OpenAiCompatConfig::custom("local", format!("http://{addr}/v1"));
    cfg.retry = fast_retry(2);
    let events = collect(&OpenAiCompatProvider::new(cfg).unwrap())
        .await
        .unwrap();
    assert!(events.contains(&StreamEvent::TextDelta("hey".into())));
    server.join().unwrap();
}

/// Connection refused is transient, but the retry budget is still bounded.
#[tokio::test]
async fn refused_connections_give_up_after_the_retry_budget() {
    let addr = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let mut cfg = OpenAiCompatConfig::custom("local", format!("http://{addr}/v1"));
    cfg.retry = fast_retry(2);
    let err = collect(&OpenAiCompatProvider::new(cfg).unwrap())
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Http(_)), "{err}");
}
