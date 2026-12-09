//! Fetching against a local mock server. The server listens on loopback, which is blocked
//! by default, so most tests allow `127.0.0.1` the way a user would in the config.

use codeforme_web::{FetchRequest, Method, Page, WebClient, WebConfig, WebError};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ARTICLE: &str = include_str!("fixtures/article.html");
const NO_ARTICLE: &str = include_str!("fixtures/no_article.html");

fn config(cache_dir: Option<&std::path::Path>) -> WebConfig {
    let mut config = WebConfig {
        allow: vec!["127.0.0.1".into()],
        timeout: Duration::from_secs(5),
        host_interval: Duration::ZERO,
        ..WebConfig::default()
    };
    config.cache.enabled = cache_dir.is_some();
    config.cache.dir = cache_dir.map(Into::into);
    config
}

fn html(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/html; charset=utf-8")
}

async fn get(client: &WebClient, url: &str, full_page: bool) -> Result<Page, WebError> {
    let cancel = CancellationToken::new();
    client
        .fetch(FetchRequest {
            url,
            full_page,
            host_denied: &|_| false,
            cancel: &cancel,
        })
        .await
}

async fn fetch_denying(client: &WebClient, url: &str, denied: &str) -> Result<Page, WebError> {
    let cancel = CancellationToken::new();
    client
        .fetch(FetchRequest {
            url,
            full_page: false,
            host_denied: &|host| host == denied,
            cancel: &cancel,
        })
        .await
}

async fn page_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/post"))
        .respond_with(html(ARTICLE))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn an_article_comes_back_as_markdown_with_its_title() {
    let server = page_server().await;
    let client = WebClient::new(config(None)).unwrap();
    let page = get(&client, &format!("{}/post", server.uri()), false)
        .await
        .unwrap();
    assert_eq!(page.title.as_deref(), Some("Why Rust Pays Off"));
    assert_eq!(page.method, Some(Method::Article));
    assert!(
        page.text
            .contains("Memory safety without a garbage collector")
    );
    assert!(!page.text.contains("Subscribe to our newsletter"));
    assert!(!page.body_truncated && page.cached_age.is_none());
    assert_eq!(page.final_url, format!("{}/post", server.uri()));
    let full = get(&client, &format!("{}/post", server.uri()), true)
        .await
        .unwrap();
    assert_eq!(full.method, Some(Method::FullPage));
    assert!(full.text.contains("Subscribe to our newsletter"));
}

#[tokio::test]
async fn a_page_without_an_article_is_converted_whole() {
    let server = MockServer::start().await;
    Mock::given(path("/status"))
        .respond_with(html(NO_ARTICLE))
        .mount(&server)
        .await;
    let client = WebClient::new(config(None)).unwrap();
    let page = get(&client, &format!("{}/status", server.uri()), false)
        .await
        .unwrap();
    assert_eq!(page.method, Some(Method::FullPage));
    assert!(page.text.contains("All systems operational"));
}

#[tokio::test]
async fn a_hostile_deeply_nested_page_is_flattened_not_parsed() {
    let depth = 100_000;
    let body = format!(
        "<html><body>{}the real text{}</body></html>",
        "<div>".repeat(depth),
        "</div>".repeat(depth)
    );
    let server = MockServer::start().await;
    Mock::given(path("/deep"))
        .respond_with(html(&body))
        .mount(&server)
        .await;
    let client = WebClient::new(config(None)).unwrap();
    for full_page in [false, true] {
        let started = std::time::Instant::now();
        let page = get(&client, &format!("{}/deep", server.uri()), full_page)
            .await
            .unwrap();
        assert_eq!(page.method, Some(Method::PlainText));
        assert_eq!(page.text, "the real text");
        assert!(started.elapsed() < Duration::from_secs(4));
    }
}

#[tokio::test]
async fn content_type_table() {
    // (content type, body, accepted, text expected in the answer or in the error)
    let cases: &[(&str, &[u8], bool, &str)] = &[
        ("text/plain", b"just words", true, "just words"),
        ("application/json", br#"{"a": 1}"#, true, r#"{"a": 1}"#),
        ("text/markdown", b"# Title", true, "# Title"),
        ("text/plain; charset=iso-8859-1", b"caf\xe9", true, "caf\u{e9}"),
        ("text/html; charset=iso-8859-1", b"<p>caf\xe9 and enough text to be a page of its own, padded out so Readability keeps it: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa</p>", true, "caf\u{e9}"),
        ("image/png", b"\x89PNG\r\n", false, "image/png"),
        ("application/pdf", b"%PDF-1.4", false, "application/pdf"),
        ("application/octet-stream", b"MZ\x00\x01binary", false, "application/octet-stream"),
    ];
    for (content_type, body, accepted, want) in cases {
        let server = MockServer::start().await;
        Mock::given(path("/x"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body.to_vec(), content_type))
            .mount(&server)
            .await;
        let client = WebClient::new(config(None)).unwrap();
        let got = get(&client, &format!("{}/x", server.uri()), false).await;
        match (got, accepted) {
            (Ok(page), true) => assert!(page.text.contains(want), "{content_type}: {}", page.text),
            (Err(e), false) => {
                assert!(matches!(e, WebError::Binary { .. }), "{e}");
                assert!(e.to_string().contains(want), "{e}");
            }
            (other, _) => panic!("{content_type}: {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_body_over_the_limit_is_cut_and_marked() {
    let server = MockServer::start().await;
    Mock::given(path("/big"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("x".repeat(10_000), "text/plain"))
        .mount(&server)
        .await;
    let mut cfg = config(None);
    cfg.max_body_bytes = 1000;
    let client = WebClient::new(cfg).unwrap();
    let page = get(&client, &format!("{}/big", server.uri()), false)
        .await
        .unwrap();
    assert!(page.body_truncated);
    assert_eq!(page.text.len(), 1000);
}

#[tokio::test]
async fn a_slow_server_times_out() {
    let server = MockServer::start().await;
    Mock::given(path("/slow"))
        .respond_with(html("<p>late</p>").set_delay(Duration::from_secs(5)))
        .mount(&server)
        .await;
    let mut cfg = config(None);
    cfg.timeout = Duration::from_millis(300);
    let client = WebClient::new(cfg).unwrap();
    let err = get(&client, &format!("{}/slow", server.uri()), false)
        .await
        .unwrap_err();
    assert!(matches!(err, WebError::Timeout(_)), "{err}");
}

#[tokio::test]
async fn cancelling_stops_the_fetch() {
    let server = MockServer::start().await;
    Mock::given(path("/slow"))
        .respond_with(html("<p>late</p>").set_delay(Duration::from_secs(5)))
        .mount(&server)
        .await;
    let client = WebClient::new(config(None)).unwrap();
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        trigger.cancel();
    });
    let url = format!("{}/slow", server.uri());
    let err = client
        .fetch(FetchRequest {
            url: &url,
            full_page: false,
            host_denied: &|_| false,
            cancel: &cancel,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, WebError::Cancelled), "{err}");
}

#[tokio::test]
async fn http_errors_and_bad_urls_say_what_happened() {
    let server = MockServer::start().await;
    Mock::given(path("/gone"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let client = WebClient::new(config(None)).unwrap();
    let err = get(&client, &format!("{}/gone", server.uri()), false)
        .await
        .unwrap_err();
    assert!(matches!(err, WebError::Status { status: 404, .. }), "{err}");
    for (url, needle) in [
        ("file:///etc/passwd", "only http and https"),
        ("ftp://example.com/x", "only http and https"),
        ("javascript:alert(1)", "only http and https"),
        ("not a url", "not a valid URL"),
        ("https://", "not a valid URL"),
    ] {
        let err = get(&client, url, false).await.unwrap_err();
        assert!(err.to_string().contains(needle), "{url}: {err}");
    }
}

#[tokio::test]
async fn urls_with_credentials_are_refused_and_never_cached() {
    let server = page_server().await;
    let dir = tempfile::tempdir().unwrap();
    let client = WebClient::new(config(Some(dir.path()))).unwrap();
    let port = server.address().port();
    for userinfo in ["user:secret@", "user@", ":secret@"] {
        let url = format!("http://{userinfo}127.0.0.1:{port}/post");
        let err = get(&client, &url, false).await.unwrap_err();
        assert!(matches!(err, WebError::UserInfo(_)), "{err}");
        let msg = err.to_string();
        assert!(
            msg.contains("127.0.0.1") && !msg.contains("secret"),
            "{msg}"
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
    assert!(!dir.path().exists() || std::fs::read_dir(dir.path()).unwrap().next().is_none());
}

#[tokio::test]
async fn a_redirect_to_a_url_with_credentials_is_refused() {
    let server = MockServer::start().await;
    let target = format!("http://u:p@127.0.0.1:{}/x", server.address().port());
    Mock::given(path("/go"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", target.as_str()))
        .mount(&server)
        .await;
    let client = WebClient::new(config(None)).unwrap();
    let err = get(&client, &format!("{}/go", server.uri()), false)
        .await
        .unwrap_err();
    assert!(matches!(err, WebError::UserInfo(_)), "{err}");
}

#[tokio::test]
async fn redirects_are_followed_within_the_limit() {
    let server = page_server().await;
    Mock::given(path("/a"))
        .respond_with(ResponseTemplate::new(301).insert_header("location", "/b"))
        .mount(&server)
        .await;
    Mock::given(path("/b"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/post#frag"))
        .mount(&server)
        .await;
    let client = WebClient::new(config(None)).unwrap();
    let page = get(&client, &format!("{}/a", server.uri()), false)
        .await
        .unwrap();
    assert_eq!(
        page.final_url,
        format!("{}/post", server.uri()),
        "the final URL is reported"
    );

    let mut cfg = config(None);
    cfg.max_redirects = 1;
    let client = WebClient::new(cfg).unwrap();
    let err = get(&client, &format!("{}/a", server.uri()), false)
        .await
        .unwrap_err();
    assert!(matches!(err, WebError::TooManyRedirects(1)), "{err}");

    Mock::given(path("/loop"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/loop"))
        .mount(&server)
        .await;
    let client = WebClient::new(config(None)).unwrap();
    let err = get(&client, &format!("{}/loop", server.uri()), false)
        .await
        .unwrap_err();
    assert!(matches!(err, WebError::TooManyRedirects(_)), "{err}");
}

#[tokio::test]
async fn loopback_and_private_addresses_are_blocked_by_default() {
    let server = page_server().await;
    let client = WebClient::new(WebConfig::default()).unwrap();
    let port = server.address().port();
    for url in [
        format!("{}/post", server.uri()),
        format!("http://localhost:{port}/post"),
        format!("http://[::1]:{port}/post"),
        "http://169.254.169.254/latest/meta-data".to_string(),
        "http://10.1.2.3/".to_string(),
        "http://[::ffff:127.0.0.1]/".to_string(),
        "http://0.0.0.0/".to_string(),
        "http://2130706433/".to_string(), // 127.0.0.1 as one decimal number
        "http://0x7f000001/".to_string(), // ... as hex
        "http://0x7f.0.0.1/".to_string(),
        "http://0177.0.0.1/".to_string(), // ... as octal
        "http://127.1/".to_string(),      // ... shortened
        "http://[::7f00:1]/".to_string(), // IPv4-compatible IPv6
        "http://[::127.0.0.1]/".to_string(),
        "http://[2001::1]/".to_string(), // Teredo
        "http://[64:ff9b:1::1]/".to_string(),
        "http://192.88.99.1/".to_string(),
    ] {
        let err = get(&client, &url, false).await.unwrap_err();
        assert!(matches!(err, WebError::Blocked(_)), "{url}: {err}");
        assert!(err.to_string().contains("allow"), "{url}: {err}");
    }
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "nothing reached the server"
    );
}

#[tokio::test]
async fn a_host_name_that_resolves_to_loopback_is_checked_at_connection_time() {
    let server = page_server().await;
    let port = server.address().port();
    // allowed by name only: `localhost` passes, the same address as a literal does not
    let mut cfg = config(None);
    cfg.allow = vec!["localhost".into()];
    let client = WebClient::new(cfg).unwrap();
    let ok = get(&client, &format!("http://localhost:{port}/post"), false).await;
    assert!(ok.is_ok(), "{ok:?}");
    let err = get(&client, &format!("http://127.0.0.1:{port}/post"), false)
        .await
        .unwrap_err();
    assert!(matches!(err, WebError::Blocked(_)), "{err}");
}

#[tokio::test]
async fn a_redirect_to_a_private_address_is_blocked() {
    let server = page_server().await;
    let port = server.address().port();
    // `localhost` is allowed, so the first hop works; the hops after it are not
    for target in [
        format!("http://127.0.0.1:{port}/post"),
        "http://169.254.169.254/latest/meta-data".to_string(),
        "http://[::1]/".to_string(),
        "http://10.0.0.1/".to_string(),
        "file:///etc/passwd".to_string(),
    ] {
        let hop = MockServer::start().await;
        Mock::given(path("/go"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", target.as_str()))
            .mount(&hop)
            .await;
        let mut cfg = config(None);
        cfg.allow = vec!["localhost".into()];
        let client = WebClient::new(cfg).unwrap();
        let hop_port = hop.address().port();
        let err = get(&client, &format!("http://localhost:{hop_port}/go"), false)
            .await
            .unwrap_err();
        assert!(
            matches!(err, WebError::Blocked(_) | WebError::Scheme(_)),
            "{target}: {err}"
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_denied_host_is_refused_even_through_a_redirect() {
    let server = page_server().await;
    let hop = MockServer::start().await;
    let target = format!("http://127.0.0.1:{}/post", server.address().port());
    Mock::given(path("/go"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", target.as_str()))
        .mount(&hop)
        .await;
    let mut cfg = config(None);
    cfg.allow = vec!["localhost".into(), "127.0.0.1".into()];
    let client = WebClient::new(cfg).unwrap();
    let cancel = CancellationToken::new();
    // the first host is fine; the host the redirect leads to is not
    let url = format!("http://localhost:{}/go", hop.address().port());
    let err = client
        .fetch(FetchRequest {
            url: &url,
            full_page: false,
            host_denied: &|host| host == "127.0.0.1",
            cancel: &cancel,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(&err, WebError::HostDenied(h) if h == "127.0.0.1"),
        "{err}"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn robots_txt_decides_what_may_be_fetched() {
    let server = page_server().await;
    Mock::given(path("/robots.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "User-agent: *\nDisallow: /private/\n\nUser-agent: codeforme\nDisallow: /post/blocked\n",
        ))
        .expect(1) // read once for the origin, however many pages follow
        .mount(&server)
        .await;
    Mock::given(path("/private/x"))
        .respond_with(html("<p>secret</p>"))
        .mount(&server)
        .await;
    Mock::given(path("/post/blocked"))
        .respond_with(html("<p>secret</p>"))
        .mount(&server)
        .await;
    let client = WebClient::new(config(None)).unwrap();
    let base = server.uri();
    assert!(get(&client, &format!("{base}/post"), false).await.is_ok());
    // a group for our own name replaces the `*` group
    assert!(
        get(&client, &format!("{base}/private/x"), false)
            .await
            .is_ok()
    );
    let err = get(&client, &format!("{base}/post/blocked"), false)
        .await
        .unwrap_err();
    assert!(matches!(err, WebError::RobotsDisallow { .. }), "{err}");
    assert!(err.to_string().contains("robots.txt"), "{err}");
}

#[tokio::test]
async fn the_star_group_applies_when_there_is_none_for_us() {
    let server = page_server().await;
    Mock::given(path("/robots.txt"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("User-agent: *\nDisallow: /post\n"),
        )
        .mount(&server)
        .await;
    let client = WebClient::new(config(None)).unwrap();
    let err = get(&client, &format!("{}/post", server.uri()), false)
        .await
        .unwrap_err();
    assert!(matches!(err, WebError::RobotsDisallow { .. }), "{err}");
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.url.path() == "/robots.txt"),
        "the page itself was never requested"
    );
}

#[tokio::test]
async fn a_missing_robots_txt_allows_and_an_unreadable_one_forbids() {
    // (robots.txt status, page fetch succeeds)
    for (status, ok) in [(404, true), (403, true), (500, false), (503, false)] {
        let server = page_server().await;
        Mock::given(path("/robots.txt"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let client = WebClient::new(config(None)).unwrap();
        let got = get(&client, &format!("{}/post", server.uri()), false).await;
        assert_eq!(got.is_ok(), ok, "robots.txt {status}: {got:?}");
        if !ok {
            assert!(matches!(
                got.unwrap_err(),
                WebError::RobotsUnavailable { .. }
            ));
        }
    }
}

#[tokio::test]
async fn robots_txt_is_applied_to_every_redirect_hop() {
    let server = page_server().await;
    Mock::given(path("/robots.txt"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("User-agent: *\nDisallow: /post\n"),
        )
        .mount(&server)
        .await;
    Mock::given(path("/go"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/post"))
        .mount(&server)
        .await;
    let client = WebClient::new(config(None)).unwrap();
    let err = get(&client, &format!("{}/go", server.uri()), false)
        .await
        .unwrap_err();
    assert!(matches!(err, WebError::RobotsDisallow { .. }), "{err}");
}

#[tokio::test]
async fn the_user_agent_is_the_product_and_nothing_else() {
    let server = page_server().await;
    let client = WebClient::new(config(None)).unwrap();
    get(&client, &format!("{}/post", server.uri()), false)
        .await
        .unwrap();
    let seen = server.received_requests().await.unwrap();
    assert!(!seen.is_empty());
    for request in seen {
        let agent = request
            .headers
            .get("user-agent")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(agent, codeforme_web::user_agent());
        assert!(agent.starts_with("codeforme/"), "{agent}");
    }
}

#[tokio::test]
async fn a_cached_page_is_served_without_the_network_until_it_expires() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/post"))
        .respond_with(html(ARTICLE))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let client = WebClient::new(config(Some(dir.path()))).unwrap();
    let url = format!("{}/post", server.uri());
    let first = get(&client, &url, false).await.unwrap();
    assert!(first.cached_age.is_none());
    let second = get(&client, &url, false).await.unwrap();
    assert!(second.cached_age.is_some());
    assert_eq!(
        (&second.text, &second.title, second.method),
        (&first.text, &first.title, first.method)
    );
    // the cache is on disk: a new client sees it too
    let other = WebClient::new(config(Some(dir.path()))).unwrap();
    assert!(get(&other, &url, false).await.unwrap().cached_age.is_some());
    // the other mode is a different entry
    server.verify().await;
}

#[tokio::test]
async fn a_cached_page_is_not_served_once_its_final_host_is_denied() {
    let server = page_server().await;
    let hop = MockServer::start().await;
    let target = format!("http://127.0.0.1:{}/post", server.address().port());
    Mock::given(path("/go"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", target.as_str()))
        .mount(&hop)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(Some(dir.path()));
    cfg.allow = vec!["localhost".into(), "127.0.0.1".into()];
    let client = WebClient::new(cfg).unwrap();
    let url = format!("http://localhost:{}/go", hop.address().port());
    assert!(
        fetch_denying(&client, &url, "nobody")
            .await
            .unwrap()
            .cached_age
            .is_none()
    );
    assert!(
        fetch_denying(&client, &url, "nobody")
            .await
            .unwrap()
            .cached_age
            .is_some()
    );
    // the user denies the host the redirect ended at: the cache must not bypass the rule
    let err = fetch_denying(&client, &url, "127.0.0.1").await.unwrap_err();
    assert!(
        matches!(&err, WebError::HostDenied(h) if h == "127.0.0.1"),
        "{err}"
    );
}

#[tokio::test]
async fn an_expired_or_disabled_cache_fetches_again() {
    for (enabled, ttl_secs) in [(true, 0), (false, 3600)] {
        let server = MockServer::start().await;
        Mock::given(path("/post"))
            .respond_with(html(ARTICLE))
            .expect(2)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(Some(dir.path()));
        cfg.cache.enabled = enabled;
        cfg.cache.ttl = Duration::from_secs(ttl_secs);
        let client = WebClient::new(cfg).unwrap();
        let url = format!("{}/post", server.uri());
        get(&client, &url, false).await.unwrap();
        let again = get(&client, &url, false).await.unwrap();
        assert!(again.cached_age.is_none());
        server.verify().await;
    }
}

#[tokio::test]
async fn a_bad_allow_entry_is_refused_when_the_client_is_made() {
    let mut cfg = config(None);
    cfg.allow = vec!["10.0.0.0/99".into()];
    let err = WebClient::new(cfg).err().expect("must fail");
    assert!(err.to_string().contains("allow"), "{err}");
}

/// Needs the real internet, so it is not part of the default run:
/// `cargo test -p codeforme-web --test fetch -- --ignored`.
#[tokio::test]
#[ignore = "needs network access"]
async fn live_fetch_of_a_public_page() {
    let client = WebClient::new(WebConfig::default()).unwrap();
    let page = get(&client, "https://example.com/", false).await.unwrap();
    assert!(page.text.contains("Example Domain"), "{}", page.text);
}

#[tokio::test]
async fn a_429_with_retry_after_backs_the_host_off_without_sending_more() {
    let server = page_server().await;
    Mock::given(path("/limited"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "120"))
        .mount(&server)
        .await;
    let client = WebClient::new(config(None)).unwrap();
    let base = server.uri();
    let first = get(&client, &format!("{base}/limited"), false)
        .await
        .unwrap_err();
    assert!(
        matches!(
            first,
            WebError::RateLimited {
                retry_after_secs: 119..=120,
                ..
            }
        ),
        "{first}"
    );
    assert!(first.to_string().contains("slow down"), "{first}");
    let seen = server.received_requests().await.unwrap().len();
    // a different path of the same host is refused too, and nothing reaches the server
    let second = get(&client, &format!("{base}/post"), false)
        .await
        .unwrap_err();
    assert!(matches!(second, WebError::RateLimited { .. }), "{second}");
    assert_eq!(server.received_requests().await.unwrap().len(), seen);
}

#[tokio::test]
async fn a_503_backs_off_only_when_it_says_for_how_long() {
    // (Retry-After, whether the host is backed off afterwards)
    for (retry_after, backed_off) in [(Some("30"), true), (None, false)] {
        let server = page_server().await;
        let mut busy = ResponseTemplate::new(503);
        if let Some(v) = retry_after {
            busy = busy.insert_header("retry-after", v);
        }
        Mock::given(path("/busy"))
            .respond_with(busy)
            .mount(&server)
            .await;
        let client = WebClient::new(config(None)).unwrap();
        let base = server.uri();
        let first = get(&client, &format!("{base}/busy"), false)
            .await
            .unwrap_err();
        assert_eq!(
            matches!(first, WebError::RateLimited { .. }),
            backed_off,
            "{first}"
        );
        let second = get(&client, &format!("{base}/post"), false).await;
        assert_eq!(second.is_ok(), !backed_off, "{second:?}");
    }
}

#[tokio::test]
async fn requests_to_one_host_start_a_host_interval_apart() {
    const INTERVAL: Duration = Duration::from_millis(300);
    let server = page_server().await;
    let client = WebClient::new(WebConfig {
        host_interval: INTERVAL,
        ..config(None)
    })
    .unwrap();
    let url = format!("{}/post", server.uri());
    let started = std::time::Instant::now();
    for _ in 0..3 {
        get(&client, &url, false).await.unwrap();
    }
    // the first goes at once, the next two wait one interval each (measured loosely)
    assert!(started.elapsed() >= 2 * INTERVAL - Duration::from_millis(20));
}
