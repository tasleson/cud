//! The search backends against a mock server.

use codeforme_web::{BackendConfig, KeySource, SearchError, build_backend};
use serde_json::json;
use std::time::Duration;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 64 * 1024;

/// A response header: name and value.
type Header = (&'static str, &'static str);

fn searxng(server: &MockServer) -> BackendConfig {
    BackendConfig::SearxNg { url: server.uri() }
}

fn brave(server: &MockServer, key: KeySource) -> BackendConfig {
    BackendConfig::Brave {
        url: Some(format!("{}/res/v1/web/search", server.uri())),
        key,
    }
}

async fn run(
    config: &BackendConfig,
    count: usize,
) -> Result<Vec<codeforme_web::SearchHit>, SearchError> {
    build_backend(config, Duration::from_secs(5), LIMIT)
        .unwrap()
        .search("rust async", count)
        .await
}

#[tokio::test]
async fn searxng_results_are_parsed_and_limited() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("q", "rust async"))
        .and(query_param("format", "json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": [
                {"title": "Async book", "url": "https://rust-lang.github.io/async-book/", "content": "Asynchronous <b>Programming</b> in Rust &amp; more"},
                {"title": "", "url": "https://example.com/untitled", "content": null},
                {"title": "Bad scheme", "url": "javascript:alert(1)", "content": "x"},
                {"title": "No url", "content": "x"},
                {"title": "Third", "url": "https://example.com/third", "content": "z"},
            ]
        })))
        .mount(&server)
        .await;
    let hits = run(&searxng(&server), 2).await.unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].title, "Async book");
    assert_eq!(hits[0].snippet, "Asynchronous Programming in Rust & more");
    assert_eq!(
        hits[1].title, "https://example.com/untitled",
        "an untitled hit is named by its URL"
    );
    // bad schemes and missing URLs are dropped before the limit applies
    let hits = run(&searxng(&server), 10).await.unwrap();
    assert_eq!(
        hits.iter().map(|h| h.url.as_str()).collect::<Vec<_>>(),
        [
            "https://rust-lang.github.io/async-book/",
            "https://example.com/untitled",
            "https://example.com/third",
        ]
    );
}

#[tokio::test]
async fn a_searxng_base_url_may_have_a_path() {
    let server = MockServer::start().await;
    Mock::given(path("/searx/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
        .expect(2)
        .mount(&server)
        .await;
    for base in ["/searx", "/searx/"] {
        let config = BackendConfig::SearxNg {
            url: format!("{}{base}", server.uri()),
        };
        assert!(run(&config, 5).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn brave_sends_the_key_and_reads_web_results() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/res/v1/web/search"))
        .and(query_param("q", "rust async"))
        .and(query_param("count", "3"))
        .and(header("X-Subscription-Token", "sekrit"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "web": {"results": [
                {"title": "Tokio", "url": "https://tokio.rs/", "description": "A <strong>runtime</strong> for async Rust"}
            ]}
        })))
        .mount(&server)
        .await;
    let hits = run(&brave(&server, KeySource::Literal("sekrit".into())), 3)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].snippet, "A runtime for async Rust");
    // an answer with no web section is no results, not an error
    let empty = MockServer::start().await;
    Mock::given(path("/res/v1/web/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"type": "search"})))
        .mount(&empty)
        .await;
    assert!(
        run(&brave(&empty, KeySource::Literal("k".into())), 3)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn error_answers_are_told_apart() {
    // (status, extra header, text the error must contain)
    let cases: &[(u16, Option<Header>, &str)] = &[
        (401, None, "credentials were refused (HTTP 401)"),
        (403, None, "credentials were refused (HTTP 403)"),
        (
            429,
            Some(("retry-after", "30")),
            "rate limiting requests (HTTP 429) (retry after 30)",
        ),
        (429, None, "rate limiting requests (HTTP 429);"),
        (500, None, "HTTP 500"),
        (
            302,
            Some(("location", "https://elsewhere.example/search")),
            "redirected the request to https://elsewhere.example/search",
        ),
    ];
    for (status, extra, want) in cases {
        for make in [searxng as fn(&MockServer) -> BackendConfig, |s| {
            brave(s, KeySource::Literal("k".into()))
        }] {
            let server = MockServer::start().await;
            let mut response = ResponseTemplate::new(*status).set_body_string("upstream said no");
            if let Some((name, value)) = extra {
                response = response.insert_header(*name, *value);
            }
            Mock::given(method("GET"))
                .respond_with(response)
                .mount(&server)
                .await;
            let err = run(&make(&server), 5).await.unwrap_err();
            let text = err.to_string();
            // SearXNG answers 403 when the JSON format is off, and says how to fix it
            if *status == 403 && text.contains("json format") {
                continue;
            }
            assert!(text.contains(want), "{status}: {text}");
        }
    }
}

#[tokio::test]
async fn a_searxng_403_points_at_the_json_format() {
    let server = MockServer::start().await;
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    let err = run(&searxng(&server), 5).await.unwrap_err();
    assert!(err.to_string().contains("json format"), "{err}");
}

#[tokio::test]
async fn bad_json_and_oversized_answers_are_reported() {
    for body in ["<html>not json</html>", "[1, 2]", "null", ""] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
        for config in [
            searxng(&server),
            brave(&server, KeySource::Literal("k".into())),
        ] {
            let err = run(&config, 5).await.unwrap_err();
            assert!(
                matches!(err, SearchError::BadResponse { .. }),
                "{body:?}: {err}"
            );
            assert!(err.to_string().contains("not the expected JSON"), "{err}");
        }
    }
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!(
            "{{\"results\": [], \"pad\": \"{}\"}}",
            "x".repeat(2000)
        )))
        .mount(&server)
        .await;
    let tiny = build_backend(&searxng(&server), Duration::from_secs(5), 500).unwrap();
    let err = tiny.search("q", 5).await.unwrap_err();
    assert!(err.to_string().contains("longer than 500 bytes"), "{err}");
}

#[tokio::test]
async fn a_slow_backend_times_out_and_a_dead_one_is_unreachable() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"results": []}))
                .set_delay(Duration::from_secs(5)),
        )
        .mount(&server)
        .await;
    let backend = build_backend(&searxng(&server), Duration::from_millis(200), LIMIT).unwrap();
    let err = backend.search("q", 5).await.unwrap_err();
    assert!(matches!(err, SearchError::Network { .. }), "{err}");
    let dead = BackendConfig::SearxNg {
        url: "http://127.0.0.1:1".into(),
    };
    let err = run(&dead, 5).await.unwrap_err();
    assert!(matches!(err, SearchError::Network { .. }), "{err}");
}

#[tokio::test]
async fn a_missing_key_names_the_variable_and_the_key_never_shows() {
    let server = MockServer::start().await;
    let var = "CODEFORME_TEST_BRAVE_KEY_THAT_IS_NOT_SET";
    let err = run(&brave(&server, KeySource::Env(var.into())), 5)
        .await
        .unwrap_err();
    assert!(err.to_string().contains(var), "{err}");
    let err = run(&brave(&server, KeySource::Literal("  ".into())), 5)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("empty"), "{err}");
    assert!(server.received_requests().await.unwrap().is_empty());
    // debug output of the config and of an error does not carry the key
    let config = brave(&server, KeySource::Literal("sekrit-value".into()));
    assert!(!format!("{config:?}").contains("sekrit-value"));
    let failing = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&failing)
        .await;
    let err = run(
        &brave(&failing, KeySource::Literal("sekrit-value".into())),
        5,
    )
    .await
    .unwrap_err();
    assert!(!format!("{err} {err:?}").contains("sekrit-value"));
}

#[test]
fn a_bad_url_is_refused_when_the_backend_is_built() {
    for url in ["not a url", "ftp://host/", "file:///x"] {
        let err = build_backend(
            &BackendConfig::SearxNg { url: url.into() },
            Duration::from_secs(1),
            LIMIT,
        )
        .err()
        .expect("must fail");
        assert!(err.to_string().contains("url"), "{url}: {err}");
    }
}

#[tokio::test]
async fn brave_defaults_to_the_public_endpoint() {
    let config = BackendConfig::Brave {
        url: None,
        key: KeySource::Literal("k".into()),
    };
    assert!(build_backend(&config, Duration::from_secs(1), LIMIT).is_ok());
    assert_eq!(
        codeforme_web::BRAVE_DEFAULT_URL,
        "https://api.search.brave.com/res/v1/web/search"
    );
}
