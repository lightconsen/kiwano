//! Hermetic end-to-end tests: gateway data plane against in-process mock
//! upstreams (loopback, no external network), SQLite via tempfile.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::extract::State as AxumState;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use futures_core::Stream;
use futures_util::StreamExt as _;
use kiwanod::server::{
    admin_plane_router, data_plane_router, GatewayState, ADMIN_TOKEN_HEADER, ADMIN_TOKEN_KEY,
};
use kiwanod::store::{
    now_rfc3339, Billing, Binding, LogConfig, OpenAiWire, Protocol, Provider, RequestLogEntry,
    RequestLogFilter, Store, StrategyType,
};
use serde_json::{json, Value};
use tower::ServiceExt;

const REAL_KEY: &str = "sk-real-provider-key";

/// Captured auth headers from mock upstreams (placeholder key must never leak).
type Captured = Arc<Mutex<Vec<(String, String)>>>;

/// Captured request bodies from mock upstreams (used by conversion tests).
type CapturedBodies = Arc<Mutex<Vec<Value>>>;

fn capture(state: &Captured, headers: &HeaderMap, name: &str) {
    if let Some(v) = headers.get(name).and_then(|v| v.to_str().ok()) {
        state
            .lock()
            .unwrap()
            .push((name.to_string(), v.to_string()));
    }
}

/// Spawn a mock Anthropic upstream on 127.0.0.1:0.
async fn mock_anthropic(response: MockReply) -> (String, Captured) {
    let captured: Captured = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/v1/messages",
            post(
                move |AxumState(c): AxumState<Captured>, headers: HeaderMap| {
                    let reply = response.clone();
                    async move {
                        capture(&c, &headers, "x-api-key");
                        mock_response(&reply)
                    }
                },
            ),
        )
        .with_state(captured.clone());
    (spawn(app).await, captured)
}

/// Spawn a mock OpenAI upstream on 127.0.0.1:0 (bodies not captured).
async fn mock_openai(response: MockReply) -> (String, Captured) {
    let (url, captured, _) = mock_openai_capturing_body(response).await;
    (url, captured)
}

/// Spawn a mock OpenAI upstream that also records the JSON request bodies it
/// receives (lets conversion tests assert the converted request shape).
async fn mock_openai_capturing_body(response: MockReply) -> (String, Captured, CapturedBodies) {
    let captured: Captured = Arc::new(Mutex::new(Vec::new()));
    let bodies: CapturedBodies = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                move |AxumState((c, b)): AxumState<(Captured, CapturedBodies)>,
                      headers: HeaderMap,
                      body: axum::body::Bytes| {
                    let reply = response.clone();
                    async move {
                        capture(&c, &headers, "authorization");
                        if let Ok(v) = serde_json::from_slice::<Value>(&body) {
                            b.lock().unwrap().push(v);
                        }
                        mock_response(&reply)
                    }
                },
            ),
        )
        .with_state((captured.clone(), bodies.clone()));
    let url = spawn(app).await;
    (url, captured, bodies)
}

#[derive(Clone)]
enum MockReply {
    Json(Value),
    Sse(Vec<&'static str>),
    /// A bare failure status — what a failover is for.
    Status(StatusCode),
    /// Events, then silence forever: a stream that stalled mid-flight.
    SseThenStall(Vec<&'static str>),
    /// A non-streaming body of `n` bytes — past the gateway's buffering cap.
    BigNonStreaming(usize),
}

fn mock_response(reply: &MockReply) -> Response {
    match reply {
        MockReply::Json(v) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            Json(v.clone()),
        )
            .into_response(),
        MockReply::Status(status) => (
            *status,
            [(header::CONTENT_TYPE, "application/json")],
            Json(json!({"error": {"message": "the upstream refused it"}})),
        )
            .into_response(),
        MockReply::Sse(chunks) => {
            let chunks: Vec<Result<Bytes, std::convert::Infallible>> = chunks
                .iter()
                .map(|c| Ok(Bytes::from_static(c.as_bytes())))
                .collect();
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(ChunkStream {
                    chunks,
                    idx: 0,
                    stall_after: false,
                }))
                .unwrap()
        }
        MockReply::BigNonStreaming(n) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(vec![b'x'; *n]))
            .unwrap(),
        MockReply::SseThenStall(chunks) => {
            let chunks: Vec<Result<Bytes, std::convert::Infallible>> = chunks
                .iter()
                .map(|c| Ok(Bytes::from_static(c.as_bytes())))
                .collect();
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(ChunkStream {
                    chunks,
                    idx: 0,
                    stall_after: true,
                }))
                .unwrap()
        }
    }
}

/// Emit pre-baked chunks (awkwardly split, to exercise line buffering).
struct ChunkStream {
    chunks: Vec<Result<Bytes, std::convert::Infallible>>,
    idx: usize,
    /// Keep the connection open after the chunks instead of ending the stream —
    /// an upstream that returned its headers and then went quiet.
    stall_after: bool,
}

impl Stream for ChunkStream {
    type Item = Result<Bytes, std::convert::Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.idx < self.chunks.len() {
            let item = self.chunks[self.idx].clone();
            self.idx += 1;
            Poll::Ready(Some(item))
        } else if self.stall_after {
            Poll::Pending
        } else {
            Poll::Ready(None)
        }
    }
}

async fn spawn(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{addr}")
}

fn provider(id: &str, protocol: Protocol, base_url: String) -> Provider {
    Provider {
        id: id.to_string(),
        name: format!("prov-{id}"),
        catalog_id: None,
        // No declared prices: this fixture is priced by the Hub's table.
        prices: None,
        protocol,
        // Serve both OpenAI wires unless a test says otherwise — the reading a
        // hand-added provider gets, and the one every pre-v30 row has.
        openai_wire: OpenAiWire::Both,
        base_url,
        api_path: None,
        endpoints: Vec::new(),
        api_key: Some(REAL_KEY.to_string()),
        model_default: None,
        billing: Billing::Metered,
        period_limit: None,
        limit_unit: None,
        plan_query: None,
        plan_limits: None,
        timeout_secs: None,
        retries: None,
        headers: None,
        // Direct by default, which is what every provider in these tests wants
        // except the one proxy test that sets it.
        proxy: None,
        reset_period: None,
        enabled: true,
        created_at: now_rfc3339(),
        updated_at: now_rfc3339(),
    }
}

fn bind(agent: &str, provider_id: &str, priority: i64) -> Binding {
    Binding {
        agent: agent.to_string(),
        provider_id: provider_id.to_string(),
        priority,
        weight: 1,
        win_start: None,
        win_end: None,
        enabled: true,
    }
}

async fn post_json(app: &Router, path: &str, key: Option<&str>, body: &str) -> Response {
    let mut builder = Request::builder().method("POST").uri(path);
    if let Some(k) = key {
        builder = builder.header("x-api-key", k);
    }
    app.clone()
        .oneshot(
            builder
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn response_body(response: Response) -> Bytes {
    axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap()
}

/// Wait for the async stream-usage recorder to land the row.
async fn wait_for_usage(
    state: &GatewayState,
    agent: &str,
    expected: i64,
) -> kiwanod::store::UsageTotals {
    for _ in 0..60 {
        let totals = state.store.usage_totals(Some(agent), None, None).unwrap();
        if totals.requests >= expected {
            return totals;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("usage row for agent `{agent}` not persisted in time");
}

/// Wait for the async stream recorder to land the request_logs row(s).
async fn wait_for_log(state: &GatewayState, expected: i64) -> Vec<RequestLogEntry> {
    for _ in 0..60 {
        let (rows, total) = state
            .store
            .list_request_logs(1, 10, RequestLogFilter::default())
            .unwrap();
        if total >= expected {
            return rows;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("request log row not persisted in time");
}

/// A provider that names a proxy sends through it; one that does not keeps the
/// gateway's direct route. The point of a per-provider setting is exactly this
/// asymmetry — a vendor that is only reachable through a tunnel says nothing
/// about the others, and a proxy that is down must not take them with it.
#[tokio::test]
async fn a_proxied_provider_sends_through_its_proxy_and_a_direct_one_does_not() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // A proxy that records every request it is asked to carry.
    let proxied = Arc::new(AtomicUsize::new(0));
    let counter = proxied.clone();
    let proxy = Router::new().fallback(move || {
        let c = counter.clone();
        async move {
            c.fetch_add(1, Ordering::SeqCst);
            Json(json!({"id": "from-proxy", "usage": {"input_tokens": 1, "output_tokens": 1}}))
        }
    });
    let proxy_url = spawn(proxy).await;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    // One provider behind the proxy, one direct. Both point at a host only the
    // proxy can answer for, so the direct one *must* fail — which is what
    // proves the two took different transports.
    let mut behind = provider(
        "p-proxy",
        Protocol::Anthropic,
        "http://upstream.invalid".into(),
    );
    behind.proxy = Some(proxy_url);
    store.insert_provider(&behind).unwrap();
    store
        .insert_provider(&provider(
            "p-direct",
            Protocol::Anthropic,
            "http://upstream.invalid".into(),
        ))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-proxy", 0)).unwrap();
    store.upsert_binding(&bind("codex", "p-direct", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    store
        .upsert_client_key("kw-ag-codex-test", "codex")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let hit = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"m"}"#,
    )
    .await;
    assert_eq!(
        hit.status(),
        StatusCode::OK,
        "the proxied provider answered"
    );
    let body: Value = serde_json::from_slice(&response_body(hit).await).unwrap();
    assert_eq!(body["id"], "from-proxy", "the answer came from the proxy");
    assert_eq!(proxied.load(Ordering::SeqCst), 1, "the proxy carried it");

    let direct = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-codex-test"),
        r#"{"model":"m"}"#,
    )
    .await;
    assert!(
        direct.status().is_server_error(),
        "a host only the proxy can resolve fails on the direct route, got {}",
        direct.status()
    );
    assert_eq!(
        proxied.load(Ordering::SeqCst),
        1,
        "the direct provider did not go through the proxy"
    );
}

#[tokio::test]
async fn anthropic_request_forwards_captures_usage_and_hides_placeholder_key() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let upstream_body = json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-4-5",
        "content": [{"type": "text", "text": "hello"}],
        "usage": {
            "input_tokens": 2095,
            "output_tokens": 503,
            "cache_creation_input_tokens": 2095,
            "cache_read_input_tokens": 0
        }
    });
    let (upstream_url, captured) = mock_anthropic(MockReply::Json(upstream_body.clone())).await;

    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","stream":false,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    assert_eq!(body["id"], "msg_1");
    assert_eq!(body["content"][0]["text"], "hello");

    // The real key went upstream; the placeholder key never left the gateway.
    let captured = captured.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0], ("x-api-key".to_string(), REAL_KEY.to_string()));
    drop(captured);

    // Usage metered into SQLite, attributed to agent + provider.
    let totals = state
        .store
        .usage_totals(Some("claude"), None, None)
        .unwrap();
    assert_eq!(totals.requests, 1);
    assert_eq!(totals.input_tokens, 2095);
    assert_eq!(totals.output_tokens, 503);
    assert_eq!(totals.cache_creation_tokens, 2095);

    let by_provider = state
        .store
        .usage_by_provider(Some("claude"), None, None)
        .unwrap();
    assert_eq!(by_provider.len(), 1);
    assert_eq!(by_provider[0].provider_id.as_deref(), Some("p-ant"));
}

/// The write bucket's TTL split is a **slice** of the reported total, never a
/// fifth bucket.
///
/// End to end, because this is the invariant a stored total has to keep: every
/// column, aggregate and screen means "cache writes" by `cache_creation_tokens`,
/// and an upstream that also breaks the count out by cache-entry TTL — Anthropic
/// does — must not have that breakdown counted twice. The split itself is priced
/// where the cost is computed; what this pins is that metering is untouched.
#[tokio::test]
async fn the_ttl_split_of_a_cache_write_is_not_a_second_bucket() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (upstream_url, _captured) = mock_anthropic(MockReply::Json(json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-4-5",
        "content": [{"type": "text", "text": "hello"}],
        "usage": {
            "input_tokens": 2095,
            "output_tokens": 503,
            "cache_creation_input_tokens": 2095,
            "cache_read_input_tokens": 0,
            "cache_creation": {
                "ephemeral_5m_input_tokens": 1095,
                "ephemeral_1h_input_tokens": 1000
            }
        }
    })))
    .await;

    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","stream":false,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let totals = state
        .store
        .usage_totals(Some("claude"), None, None)
        .unwrap();
    assert_eq!(totals.requests, 1);
    assert_eq!(
        totals.cache_creation_tokens, 2095,
        "the total, not the total plus its own breakdown"
    );
    // The request-log row carries the same number: the two are written from one
    // sample and must not disagree about the bucket's size.
    let (logs, _) = state
        .store
        .list_request_logs(1, 10, RequestLogFilter::default())
        .unwrap();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].cache_creation_tokens, 2095);
}

#[tokio::test]
async fn a_forwarded_response_says_who_served_it_and_a_refusal_says_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (upstream_url, _captured) = mock_anthropic(MockReply::Json(json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-4-5",
        "content": [{"type": "text", "text": "hello"}],
        "usage": {"input_tokens": 1, "output_tokens": 1}
    })))
    .await;

    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    // A served response carries the receipt — the same attribution the
    // request is metered with, so what the header says is what the ledger
    // records.
    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","stream":false,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("x-kiwano-provider").unwrap(),
        "p-ant"
    );
    assert_eq!(
        response.headers().get("x-kiwano-model").unwrap(),
        "claude-sonnet-4-5"
    );

    // A request the gateway itself refused names nobody: nothing served it.
    let response = post_json(
        &app,
        "/v1/messages",
        None,
        r#"{"model":"claude-sonnet-4-5","stream":false,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(response.headers().get("x-kiwano-provider").is_none());
    assert!(response.headers().get("x-kiwano-model").is_none());
}

/// A provider's key pool rotates across requests — but not inside a
/// conversation: the prompt cache lives behind the account the key belongs
/// to, so a session keeps its key and only new sessions spread.
#[tokio::test]
async fn a_session_keeps_its_pool_key_and_a_new_session_takes_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (upstream_url, captured) = mock_openai(MockReply::Json(json!({
        "id": "chatcmpl-1",
        "model": "gpt-4o",
        "choices": [],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1}
    })))
    .await;
    store
        .insert_provider(&provider("p-oai", Protocol::OpenAI, upstream_url))
        .unwrap();
    // A second key in the pool, so rotation has somewhere to go.
    store
        .insert_api_key("p-oai", "sk-pool-two", Some("second"))
        .unwrap();
    store.upsert_binding(&bind("codex", "p-oai", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-codex-test", "codex")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let send = |session: &str| {
        let app = app.clone();
        let session = session.to_string();
        async move {
            let response = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/chat/completions")
                        .header("content-type", "application/json")
                        .header("x-api-key", "kw-ag-codex-test")
                        .header("x-kw-session", session)
                        .body(Body::from(
                            r#"{"model":"gpt-4o","messages":[]}"#.to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            response_body(response).await;
        }
    };

    // First request of a session takes the cursor; the rest stay where it landed.
    send("s-1").await;
    send("s-1").await;
    // A new session takes the next entry of the pool.
    send("s-2").await;
    // And both pins hold, however the cursor has moved since.
    send("s-1").await;
    send("s-2").await;

    let seen: Vec<String> = captured
        .lock()
        .unwrap()
        .iter()
        .map(|(_, v)| v.clone())
        .collect();
    assert_eq!(
        seen,
        vec![
            format!("Bearer {REAL_KEY}"),
            format!("Bearer {REAL_KEY}"),
            "Bearer sk-pool-two".to_string(),
            format!("Bearer {REAL_KEY}"),
            "Bearer sk-pool-two".to_string(),
        ],
        "s-1 keeps the primary, s-2 keeps the second key, across requests"
    );
}

/// The account is on the receipt and in the ledger, and the two agree: the
/// header a client reads and the rows a report sums come from one choice.
#[tokio::test]
async fn the_same_pool_choice_reaches_the_receipt_and_both_ledger_rows() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (upstream_url, _captured) = mock_openai(MockReply::Json(json!({
        "id": "chatcmpl-1",
        "model": "gpt-4o",
        "choices": [],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1}
    })))
    .await;
    store
        .insert_provider(&provider("p-oai", Protocol::OpenAI, upstream_url))
        .unwrap();
    // The second entry is named, because a label is what a human reading the
    // report recognizes. The primary is not: it is reported as `primary`.
    store
        .insert_api_key("p-oai", "sk-pool-two", Some("personal"))
        .unwrap();
    store.upsert_binding(&bind("codex", "p-oai", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-codex-test", "codex")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let send = |session: &'static str| {
        let app = app.clone();
        async move {
            let response = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/chat/completions")
                        .header("content-type", "application/json")
                        .header("x-api-key", "kw-ag-codex-test")
                        .header("x-kw-session", session)
                        .body(Body::from(
                            r#"{"model":"gpt-4o","messages":[]}"#.to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            response
        }
    };

    // The primary serves one conversation, the named key the next.
    let response = send("s-primary").await;
    let receipt = response
        .headers()
        .get("x-kiwano-account")
        .expect("a served response says which pool entry served it")
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(receipt, "primary");
    response_body(response).await;

    let response = send("s-personal").await;
    assert_eq!(
        response.headers().get("x-kiwano-account").unwrap(),
        "personal"
    );
    response_body(response).await;

    // The metered rows carry the same names.
    let spend = state.store.upstream_key_spend("p-oai", None).unwrap();
    let named: Vec<&str> = spend.iter().map(|s| s.upstream_key.as_str()).collect();
    assert!(named.contains(&"primary"), "{named:?}");
    assert!(named.contains(&"personal"), "{named:?}");

    // And the log rows agree with them — the report is only trustworthy if the
    // two tables were written from one decision.
    let (logs, _total) = state
        .store
        .list_request_logs(1, 50, RequestLogFilter::default())
        .unwrap();
    let accounts: std::collections::BTreeSet<&str> = logs
        .iter()
        .filter_map(|l| l.upstream_key.as_deref())
        .collect();
    assert!(
        accounts.contains("primary") && accounts.contains("personal"),
        "{accounts:?}"
    );
}

#[tokio::test]
async fn sse_stream_passthrough_is_byte_exact_and_metered() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    // Events deliberately split across chunks at non-line boundaries.
    let chunks = vec![
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":25,\"output_tokens\":1,\"cache_read_input_tokens\":11,\"cache_creation_input_tokens\":3}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"he",
        "llo\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":171}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    ];
    let (upstream_url, _captured) = mock_anthropic(MockReply::Sse(chunks.clone())).await;

    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","stream":true,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("text/event-stream"));
    // The receipt rides a stream too: it names who is serving it.
    assert_eq!(
        response.headers().get("x-kiwano-provider").unwrap(),
        "p-ant"
    );
    assert_eq!(
        response.headers().get("x-kiwano-model").unwrap(),
        "claude-sonnet-4-5"
    );

    let body = response_body(response).await;
    let expected: String = chunks.concat();
    assert_eq!(String::from_utf8(body.to_vec()).unwrap(), expected);

    let totals = wait_for_usage(&state, "claude", 1).await;
    assert_eq!(totals.input_tokens, 25);
    assert_eq!(totals.output_tokens, 171); // cumulative from message_delta
    assert_eq!(totals.cache_read_tokens, 11);
    assert_eq!(totals.cache_creation_tokens, 3);
}

/// A client that hangs up mid-stream still leaves a record.
///
/// Dropping the response used to drop the sample with it — no usage row, no
/// request row — so a request the upstream had already been paid for appeared
/// nowhere. What was received is kept, and marked as not the whole response.
#[tokio::test]
async fn a_client_that_hangs_up_still_leaves_a_record() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    // One event, then silence: the client leaves while the upstream still owes
    // the rest, which is when a stream is abandoned in practice.
    let (upstream_url, _captured) = mock_anthropic(MockReply::SseThenStall(vec![
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\n",
    ]))
    .await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // Read the first event, then walk away.
    let mut body = response.into_body().into_data_stream();
    let first = body.next().await.expect("the first event").unwrap();
    assert!(!first.is_empty());
    drop(body);

    let rows = wait_for_log(&state, 1).await;
    assert_eq!(
        rows[0].status_code, 200,
        "the upstream answered; it is not a failure"
    );
    assert!(rows[0].is_streaming);
    assert!(
        rows[0].truncated,
        "the stored body is not the whole response"
    );

    let detail = state.store.get_request_log(rows[0].id).unwrap().unwrap();
    let stored = detail.response_body.expect("what arrived is kept");
    assert!(stored.contains("message_start"), "{stored}");

    // The second event — the one carrying the token counts — had not been sent
    // when the client left, so the row says it does not know rather than saying
    // zero. That distinction is the whole reason `usage_missing` exists.
    assert!(
        rows[0].usage_missing,
        "it cannot claim a number it never saw"
    );
    assert_eq!(rows[0].input_tokens, 0, "the columns stay zero with it");
}

/// The OpenAI chat chunks a native chat client sees, ending in the usage-only
/// chunk the gateway asked the upstream for.
const CHAT_STREAM: [&str; 4] = [
    "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hel\"}}]}\n\n",
    "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":4}}\n\n",
    "data: [DONE]\n\n",
];

/// A chat-completions client that never asked for usage still gets metered:
/// the gateway asks on its behalf, and takes the extra chunk back out again.
///
/// Two things have to hold at once, and they pull in opposite directions — the
/// meter needs the upstream to say what the request cost, and the client must
/// not receive a chunk it never requested.
#[tokio::test]
async fn a_chat_client_that_does_not_ask_for_usage_is_metered_and_sees_no_extra_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (upstream_url, _captured, bodies) =
        mock_openai_capturing_body(MockReply::Sse(CHAT_STREAM.to_vec())).await;
    store
        .insert_provider(&provider("p-oai", Protocol::OpenAI, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("codex", "p-oai", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-codex-test", "codex")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    // No `stream_options` of its own.
    let response = post_json(
        &app,
        "/v1/chat/completions",
        Some("kw-ag-codex-test"),
        r#"{"model":"gpt-4o","stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(response_body(response).await.to_vec()).unwrap();

    // The upstream was asked to report usage on our behalf…
    assert_eq!(
        bodies.lock().unwrap()[0]["stream_options"]["include_usage"],
        serde_json::json!(true)
    );

    // …the client never sees the chunk that request produced…
    assert!(
        !body.contains("\"choices\":[]"),
        "leaked the usage chunk: {body}"
    );
    assert!(body.contains("hel"), "the content survived: {body}");
    assert!(body.contains("[DONE]"), "and the stream still ends: {body}");

    // …and the numbers landed anyway, which is the whole point.
    let totals = wait_for_usage(&state, "codex", 1).await;
    assert_eq!(totals.input_tokens, 11);
    assert_eq!(totals.output_tokens, 4);
}

/// A client that asked for usage itself gets exactly what the upstream sent —
/// the gateway has no reason to touch the bytes, and a proxy that quietly
/// edits a stream is worse than one that never did.
#[tokio::test]
async fn a_chat_client_that_asks_for_usage_gets_its_bytes_verbatim() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (upstream_url, _captured, bodies) =
        mock_openai_capturing_body(MockReply::Sse(CHAT_STREAM.to_vec())).await;
    store
        .insert_provider(&provider("p-oai", Protocol::OpenAI, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("codex", "p-oai", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-codex-test", "codex")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/chat/completions",
        Some("kw-ag-codex-test"),
        r#"{"model":"gpt-4o","stream":true,"stream_options":{"include_usage":true},
            "messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_body(response).await;
    assert_eq!(
        String::from_utf8(body.to_vec()).unwrap(),
        CHAT_STREAM.concat(),
        "the client asked, so not one byte moves"
    );
    // And nothing was rewritten on the way out either.
    assert!(
        bodies.lock().unwrap()[0].get("stream_options").is_some(),
        "its own stream_options were left as they were"
    );
}

/// A retry leaves a row behind. The request-level row records what the client
/// finally got, so without this an attempt that failed — and that may have cost
/// the upstream real work — exists only in the daemon's text log.
#[tokio::test]
async fn a_retried_attempt_gets_its_own_row() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (upstream_url, captured) =
        mock_anthropic(MockReply::Status(StatusCode::TOO_MANY_REQUESTS)).await;
    // One retry: two attempts against the same provider.
    let mut p = provider("p-ant", Protocol::Anthropic, upstream_url);
    p.retries = Some(1);
    store.insert_provider(&p).unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(captured.lock().unwrap().len(), 2, "both attempts were sent");

    let rows = wait_for_log(&state, 2).await;
    let attempt = rows
        .iter()
        .find(|r| r.error_kind.as_deref() == Some("attempt_retryable_status"))
        .expect("the first attempt has a row of its own");
    assert_eq!(
        attempt.status_code, 429,
        "what the upstream said, not the client"
    );
    assert_eq!(attempt.provider_id.as_deref(), Some("p-ant"));
    assert!(
        attempt.usage_missing,
        "an attempt that failed reports no usage"
    );
    assert!(attempt.latency_ms.is_some(), "and how long it took to fail");

    // No second copy of the body: the request row below already carries it, and
    // one body per attempt would multiply the log by the retry count.
    let detail = state.store.get_request_log(attempt.id).unwrap().unwrap();
    assert!(detail.request_body.is_none(), "{:?}", detail.request_body);
    assert_eq!(
        detail.entry.request_size, attempt.request_size,
        "the size stays"
    );

    // The request-level row is the other one, and it carries the body.
    let request = rows
        .iter()
        .find(|r| r.error_kind.as_deref() != Some("attempt_retryable_status"))
        .expect("the request row");
    let detail = state.store.get_request_log(request.id).unwrap().unwrap();
    assert!(detail.request_body.is_some());
}

/// A streamed response reaches the client byte for byte and reaches the log
/// scrubbed. The two halves are one exchange, and this is the side where a
/// credential can arrive *from the upstream*: a provider that names the key it
/// rejected puts the user's real key in the response, not in the request.
///
/// The stored body used to be the raw capture buffer — every one-shot path went
/// through the scrubber and this one did not — so the log held whatever the
/// upstream chose to echo.
#[tokio::test]
async fn a_streamed_response_is_intact_for_the_client_and_scrubbed_in_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    // The upstream naming the key it rejected — the shape of an auth error from
    // a provider that echoes back what it was sent. Written as a literal
    // because the mock's chunks are `&'static str`; the assertion below keeps
    // the literal and the constant from drifting apart.
    const ECHOED: &str = "data: {\"type\":\"message_delta\",\"delta\":{},\"usage\":{\"output_tokens\":1},\"note\":\"rejected sk-real-provider-key\"}\n\n";
    assert!(
        ECHOED.contains(REAL_KEY),
        "the fixture has to echo the key this test is about"
    );
    let chunks = vec![
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
        ECHOED,
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    ];
    let (upstream_url, _captured) = mock_anthropic(MockReply::Sse(chunks.clone())).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","stream":true,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_body(response).await;
    let expected: String = chunks.concat();

    // The client gets exactly what the upstream sent: scrubbing is a property
    // of the log, not of the proxy, and a body mangled in transit would be a
    // far worse bug than the one being fixed.
    assert_eq!(String::from_utf8(body.to_vec()).unwrap(), expected);

    let rows = wait_for_log(&state, 1).await;
    let detail = state.store.get_request_log(rows[0].id).unwrap().unwrap();
    let stored = detail.response_body.expect("the stream was captured");
    assert!(
        !stored.contains(REAL_KEY),
        "the log kept the key the upstream echoed: {stored}"
    );
    assert!(stored.contains("[REDACTED]"), "{stored}");
}

/// The OpenAI-shaped path with no key at all: this is the request that used to
/// be attributed to Codex by path protocol and forwarded upstream on the
/// operator's real key. It is refused now, and the upstream is never called.
#[tokio::test]
async fn openai_path_without_key_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (upstream_url, captured) = mock_openai(MockReply::Json(json!({"id": "x"}))).await;
    store
        .insert_provider(&provider("p-oai", Protocol::OpenAI, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("codex", "p-oai", 0)).unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/chat/completions",
        None,
        r#"{"model":"gpt-4o","messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // The claim that matters: the provider was never called, so nothing was
    // spent on the operator's account.
    assert!(captured.lock().unwrap().is_empty());
    let totals = state.store.usage_totals(None, None, None).unwrap();
    assert_eq!(totals.requests, 0);
}

#[tokio::test]
async fn promoting_a_provider_switches_traffic_without_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (url_a, captured_a) = mock_anthropic(MockReply::Json(json!({"id": "from-a"}))).await;
    let (url_b, captured_b) = mock_anthropic(MockReply::Json(json!({"id": "from-b"}))).await;

    store
        .insert_provider(&provider("p-a", Protocol::Anthropic, url_a))
        .unwrap();
    store
        .insert_provider(&provider("p-b", Protocol::Anthropic, url_b))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-a", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let data = data_plane_router(state.clone());
    let admin = admin_plane_router(state.clone());

    // First request hits provider A.
    let response = post_json(
        &data,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"m"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    assert_eq!(body["id"], "from-a");

    // The operator promotes B, and the gateway starts spending traffic there
    // without a restart.
    //
    // Through the API, which is the only way a binding gets written now: the
    // write route re-reads the route table itself, so there is no separate
    // reload step to forget.
    let token = state
        .store
        .app_setting(ADMIN_TOKEN_KEY)
        .expect("the gateway mints its admin token at startup");
    let response = admin
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agents/claude/primary")
                .header(ADMIN_TOKEN_HEADER, &token)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"provider_id":"p-b"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let v: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    assert_eq!(v["ok"], true);

    // Next request reaches provider B; no restart happened.
    let response = post_json(
        &data,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"m"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    assert_eq!(body["id"], "from-b");

    assert_eq!(captured_a.lock().unwrap().len(), 1);
    assert_eq!(captured_b.lock().unwrap().len(), 1);
}

/// The reverse leg: an OpenAI Chat client on an Anthropic-only provider. The
/// request is converted, the response converted back, and the raw Anthropic
/// usage (where `input_tokens` excludes the cache buckets) is what is metered.
#[tokio::test]
async fn chat_inbound_converts_non_streaming_to_an_anthropic_upstream() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (upstream_url, captured, bodies) = mock_anthropic_capturing_body(MockReply::Json(json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-5-5",
        "content": [
            {"type": "text", "text": "hello"},
            {"type": "tool_use", "id": "t1", "name": "read", "input": {"p": "a"}}
        ],
        "stop_reason": "tool_use",
        "usage": {
            "input_tokens": 10,
            "output_tokens": 7,
            "cache_read_input_tokens": 30,
            "cache_creation_input_tokens": 5
        }
    })))
    .await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("codex", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-codex-test", "codex")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/chat/completions",
        Some("kw-ag-codex-test"),
        r#"{"model":"claude-sonnet-5-5","messages":[
             {"role":"system","content":"be terse"},
             {"role":"user","content":"hi"}],
           "tools":[{"type":"function","function":{"name":"read","description":"read a file",
             "parameters":{"type":"object","properties":{"p":{"type":"string"}}}}}],
           "max_tokens":256}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(body["choices"][0]["message"]["content"], "hello");
    assert_eq!(body["choices"][0]["message"]["tool_calls"][0]["id"], "t1");
    assert_eq!(
        body["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
        "read"
    );
    assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
    // Chat usage is inclusive: 10 fresh + 30 read + 5 written.
    assert_eq!(body["usage"]["prompt_tokens"], 45);
    assert_eq!(body["usage"]["prompt_tokens_details"]["cached_tokens"], 30);
    assert_eq!(
        body["usage"]["prompt_tokens_details"]["cache_write_tokens"],
        5
    );

    // The upstream saw Anthropic auth and an Anthropic body.
    assert_eq!(captured.lock().unwrap().len(), 1);
    let sent = parsed_body(&bodies);
    assert_eq!(sent["system"], "be terse");
    assert_eq!(sent["max_tokens"], 256);
    assert_eq!(sent["messages"][0]["role"], "user");
    assert_eq!(sent["tools"][0]["name"], "read");
    assert_eq!(sent["tools"][0]["input_schema"]["type"], "object");

    // Metered from the raw Anthropic body: input is fresh input only.
    let totals = state.store.usage_totals(Some("codex"), None, None).unwrap();
    assert_eq!(totals.requests, 1);
    assert_eq!(totals.input_tokens, 10);
    assert_eq!(totals.output_tokens, 7);
    assert_eq!(totals.cache_read_tokens, 30);
    assert_eq!(totals.cache_creation_tokens, 5);
}

/// Chat streaming: Anthropic events become Chat chunks, the usage chunk is
/// scanned for metering and then withheld from a client that never asked for it.
#[tokio::test]
async fn chat_inbound_converts_anthropic_sse_to_chat_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let sse = vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-sonnet-5-5\",\"usage\":{\"input_tokens\":6,\"cache_read_input_tokens\":5}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hel\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    ];
    let (upstream_url, _captured) = mock_anthropic(MockReply::Sse(sse)).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("codex", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-codex-test", "codex")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/chat/completions",
        Some("kw-ag-codex-test"),
        r#"{"model":"claude-sonnet-5-5","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = String::from_utf8(response_body(response).await.to_vec()).unwrap();
    assert!(text.contains("\"content\":\"hel\""), "{text}");
    assert!(text.contains("\"finish_reason\":\"stop\""), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    assert!(
        !text.contains("event:"),
        "the client speaks Chat, not events"
    );
    assert!(
        !text.contains("\"prompt_tokens\""),
        "a client that did not ask for usage must not see the chunk"
    );

    // Metering still saw it: the converted usage is inclusive, so the stored
    // input is 6 fresh + 5 read.
    let totals = wait_for_usage(&state, "codex", 1).await;
    assert_eq!(totals.input_tokens, 11);
    assert_eq!(totals.output_tokens, 4);
    assert_eq!(totals.cache_read_tokens, 5);
}

/// …and the client that *did* ask for usage gets the chunk, unchanged in shape.
#[tokio::test]
async fn chat_inbound_stream_keeps_the_usage_chunk_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let sse = vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-sonnet-5-5\",\"usage\":{\"input_tokens\":6,\"cache_read_input_tokens\":5}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    ];
    let (upstream_url, _captured) = mock_anthropic(MockReply::Sse(sse)).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("codex", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-codex-test", "codex")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state);

    let response = post_json(
        &app,
        "/v1/chat/completions",
        Some("kw-ag-codex-test"),
        r#"{"model":"claude-sonnet-5-5","messages":[{"role":"user","content":"hi"}],
           "stream":true,"stream_options":{"include_usage":true}}"#,
    )
    .await;
    let text = String::from_utf8(response_body(response).await.to_vec()).unwrap();
    assert!(text.contains("\"prompt_tokens\":11"), "{text}");
    assert!(text.contains("\"cached_tokens\":5"), "{text}");
}

/// Responses non-streaming: `responses_to_chat` then `chat_to_anthropic`, and
/// the answer back through `anthropic_to_chat` -> `chat_to_responses`.
#[tokio::test]
async fn responses_inbound_converts_non_streaming_to_an_anthropic_upstream() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (upstream_url, captured, bodies) = mock_anthropic_capturing_body(MockReply::Json(json!({
        "id": "msg_2",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-5-5",
        "content": [
            {"type": "text", "text": "hello"},
            {"type": "tool_use", "id": "call_1", "name": "read", "input": {"p": "a"}}
        ],
        "stop_reason": "tool_use",
        "usage": {
            "input_tokens": 10,
            "output_tokens": 7,
            "cache_read_input_tokens": 30,
            "cache_creation_input_tokens": 5
        }
    })))
    .await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("codex", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-codex-test", "codex")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/responses",
        Some("kw-ag-codex-test"),
        r#"{"model":"claude-sonnet-5-5","instructions":"be terse","store":false,
           "input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}],
           "max_output_tokens":100}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    assert_eq!(body["object"], "response");
    assert_eq!(body["status"], "completed");
    let output = body["output"].as_array().unwrap();
    let text_item = output.iter().find(|i| i["type"] == "message").unwrap();
    assert_eq!(text_item["content"][0]["text"], "hello");
    let call = output
        .iter()
        .find(|i| i["type"] == "function_call")
        .unwrap();
    assert_eq!(call["name"], "read");
    assert_eq!(call["call_id"], "call_1");
    assert_eq!(call["arguments"], "{\"p\":\"a\"}");
    // Inclusive input, with the cache buckets alongside.
    assert_eq!(body["usage"]["input_tokens"], 45);
    assert_eq!(body["usage"]["input_tokens_details"]["cached_tokens"], 30);
    assert_eq!(body["usage"]["cache_creation_input_tokens"], 5);

    let sent = parsed_body(&bodies);
    assert_eq!(sent["system"], "be terse");
    assert_eq!(sent["max_tokens"], 100);
    assert_eq!(sent["messages"][0]["role"], "user");
    assert_eq!(captured.lock().unwrap().len(), 1);

    let totals = state.store.usage_totals(Some("codex"), None, None).unwrap();
    assert_eq!(totals.input_tokens, 10);
    assert_eq!(totals.output_tokens, 7);
    assert_eq!(totals.cache_read_tokens, 30);
    assert_eq!(totals.cache_creation_tokens, 5);
}

/// Responses streaming: Anthropic events go through Chat and come out as the
/// typed Responses sequence, with usage on `response.completed`.
#[tokio::test]
async fn responses_inbound_converts_anthropic_sse_to_responses_events() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let sse = vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_3\",\"model\":\"claude-sonnet-5-5\",\"usage\":{\"input_tokens\":6,\"cache_read_input_tokens\":5}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    ];
    let (upstream_url, _captured) = mock_anthropic(MockReply::Sse(sse)).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("codex", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-codex-test", "codex")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/responses",
        Some("kw-ag-codex-test"),
        r#"{"model":"claude-sonnet-5-5","input":"hi","stream":true}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = String::from_utf8(response_body(response).await.to_vec()).unwrap();
    assert!(text.contains("event: response.created"), "{text}");
    assert!(text.contains("event: response.output_text.delta"), "{text}");
    assert!(text.contains("event: response.completed"), "{text}");
    assert!(
        !text.contains("chat.completion.chunk"),
        "the client speaks Responses, not Chat"
    );

    let totals = wait_for_usage(&state, "codex", 1).await;
    assert_eq!(totals.input_tokens, 11);
    assert_eq!(totals.output_tokens, 4);
    assert_eq!(totals.cache_read_tokens, 5);
}

/// Anthropic `/v1/messages` on an OpenAI-compatible provider: non-streaming
/// request converted by adapters, response converted back, usage metered.
#[tokio::test]
async fn anthropic_inbound_converts_non_streaming_to_openai_upstream() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let upstream_body = json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "model": "gpt-4o",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi from openai"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 42, "completion_tokens": 7,
                  "prompt_tokens_details": {"cached_tokens": 32}, "total_tokens": 49}
    });
    let (upstream_url, captured, bodies) =
        mock_openai_capturing_body(MockReply::Json(upstream_body)).await;

    store
        .insert_provider(&provider("p-oai", Protocol::OpenAI, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-oai", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","max_tokens":128,"stream":false,
            "messages":[{"role":"user","content":"hello"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // Response is a valid Anthropic message converted from the OpenAI body.
    // adapters conserves cache tokens: input_tokens excludes the cached
    // 32 (input + cache_read == prompt_tokens).
    let body: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    assert_eq!(body["type"], "message");
    assert_eq!(body["id"], "chatcmpl-1");
    assert_eq!(body["content"][0]["text"], "hi from openai");
    assert_eq!(body["usage"]["input_tokens"], 10);
    assert_eq!(body["usage"]["cache_read_input_tokens"], 32);
    assert_eq!(body["usage"]["output_tokens"], 7);

    // The upstream saw a converted OpenAI chat request with Bearer auth.
    assert_eq!(
        captured
            .lock()
            .unwrap()
            .last()
            .map(|(k, v)| (k.as_str(), v.as_str())),
        Some(("authorization", format!("Bearer {REAL_KEY}").as_str()))
    );
    let sent = bodies.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["model"], "claude-sonnet-4-5");
    assert!(sent[0]["messages"].is_array());
    // Anthropic-only fields must not leak through the conversion.
    assert!(sent[0].get("max_tokens").is_none() || sent[0]["max_tokens"].is_number());
    assert!(sent[0].get("system").is_none());

    // Usage metered from the upstream OpenAI usage block.
    let totals = state
        .store
        .usage_totals(Some("claude"), None, None)
        .unwrap();
    assert_eq!(totals.requests, 1);
    assert_eq!(totals.input_tokens, 42);
    assert_eq!(totals.output_tokens, 7);
    assert_eq!(totals.cache_read_tokens, 32);
}

/// Anthropic `/v1/messages` (stream) on an OpenAI-compatible provider: the
/// OpenAI chunk stream is converted into an Anthropic event stream and usage
/// is captured from the converted events.
#[tokio::test]
async fn anthropic_inbound_converts_openai_sse_stream_to_anthropic_events() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    // OpenAI chat chunks with usage on the final (choices-less) chunk.
    let chunks = vec![
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hel\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":4,\"prompt_tokens_details\":{\"cached_tokens\":5}}}\n\n",
        "data: [DONE]\n\n",
    ];
    let (upstream_url, _captured, bodies) =
        mock_openai_capturing_body(MockReply::Sse(chunks)).await;

    store
        .insert_provider(&provider("p-oai", Protocol::OpenAI, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-oai", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","stream":true,
            "messages":[{"role":"user","content":"hello"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("text/event-stream"));

    let body = response_body(response).await;
    let text = String::from_utf8(body.to_vec()).unwrap();

    // The client sees a genuine Anthropic event stream.
    assert!(text.contains("event: message_start"), "got:\n{text}");
    assert!(text.contains("event: content_block_start"));
    assert!(text.contains("\"text_delta\""), "got:\n{text}");
    assert!(text.contains("event: message_delta"));
    assert!(text.contains("\"stop_reason\":\"end_turn\""));
    assert!(text.contains("event: message_stop"));

    // message_start opens the stream; OpenAI upstreams only attach usage to
    // the final chunk, so the full metered usage lands on message_delta
    // (cache-conserved: input = prompt 11 - cached 5).
    let events: Vec<Value> = text
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .map(|payload| serde_json::from_str::<Value>(payload).unwrap())
        .collect();
    assert!(events
        .iter()
        .any(|e| e["type"] == "message_start" && e["message"]["usage"]["input_tokens"] == 0));
    let delta = events
        .iter()
        .find(|e| e["type"] == "message_delta")
        .expect("converted stream must end with message_delta");
    assert_eq!(delta["usage"]["input_tokens"], 6);
    assert_eq!(delta["usage"]["cache_read_input_tokens"], 5);
    assert_eq!(delta["usage"]["output_tokens"], 4);

    // The upstream saw a converted streaming OpenAI request that asks for
    // usage in the stream (adapters injects stream_options.include_usage).
    // Scoped: the guard must be released before the await below.
    {
        let sent = bodies.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["stream"], true);
        assert_eq!(
            sent[0]["stream_options"]["include_usage"], true,
            "usage capture depends on include_usage injection"
        );
    }

    // Usage metered from the converted Anthropic usage events
    // (cache-conserved values, matching what the client observed).
    let totals = wait_for_usage(&state, "claude", 1).await;
    assert_eq!(totals.input_tokens, 6);
    assert_eq!(totals.output_tokens, 4);
    assert_eq!(totals.cache_read_tokens, 5);
}

/// An agent the user defined routes like any other, and meters under its own
/// name — the whole premise being that the gateway only ever needed a key and a
/// route, never a registry entry.
///
/// This crate cannot call `kiwano_core::vm::add_custom_agent` (core depends on
/// this one), so the three rows it writes are written here directly: the agent's
/// own row, its placeholder key, and its binding. If that ever stops being the
/// whole of it, this test is where it shows up.
#[tokio::test]
async fn a_user_defined_agents_key_routes_and_meters() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let agent = "long-tasks-3f9a";

    let (upstream_url, captured) = mock_anthropic(MockReply::Json(json!({
        "id": "msg_1",
        "type": "message",
        "model": "claude-sonnet-4-5",
        "usage": {"input_tokens": 11, "output_tokens": 3}
    })))
    .await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind(agent, "p-ant", 0)).unwrap();
    store
        .insert_custom_agent(&kiwanod::store::CustomAgent {
            id: agent.to_string(),
            label: "Long tasks".to_string(),
            note: None,
            // The gateway routes by key and never looks at this (v24) — the
            // column exists for the UI to say what the agent speaks.
            protocol: Some("openai".to_string()),
            created_at: kiwanod::store::now_rfc3339(),
        })
        .unwrap();
    store
        .upsert_client_key("kw-ag-long-tasks-3f9a-0001", agent)
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-long-tasks-3f9a-0001"),
        r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response_body(response).await;

    // The real key went upstream, the placeholder never did — same contract as
    // any built-in agent's traffic. Scoped so the guard is released before the
    // await below (a std guard across an await is a clippy error, not a style
    // preference: the task can be suspended holding it).
    {
        let seen = captured.lock().unwrap();
        assert_eq!(
            seen.last().map(|(k, v)| (k.as_str(), v.as_str())),
            Some(("x-api-key", REAL_KEY))
        );
    }

    // …and it is accounted under the agent the key names, which is the point of
    // having defined it.
    let totals = wait_for_usage(&state, agent, 1).await;
    assert_eq!(totals.input_tokens, 11);
    assert_eq!(totals.output_tokens, 3);
}

/// The Gemini family is gone with its protocol and its agent: nothing speaks
/// `/v1beta` any more, so a stray request is refused as an unknown path rather
/// than routed to a provider in the wrong shape.
#[tokio::test]
async fn gemini_inbound_passthrough_meters_usage_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let upstream_body = json!({
        "candidates": [{"content": {"parts": [{"text": "hello"}], "role": "model"}}],
        "modelVersion": "gemini-2.5-pro",
        "usageMetadata": {"promptTokenCount": 88, "candidatesTokenCount": 31,
                          "cachedContentTokenCount": 12, "totalTokenCount": 119}
    });
    let (upstream_url, captured) = mock_gemini(MockReply::Json(upstream_body)).await;

    store
        .insert_provider(&provider("p-gem", Protocol::Gemini, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("gemini", "p-gem", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-gemini-test", "gemini")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1beta/models/gemini-2.5-pro:generateContent")
                .header("content-type", "application/json")
                .header("x-goog-api-key", "kw-ag-gemini-test")
                .body(Body::from(r#"{"contents":[{"parts":[{"text":"hi"}]}]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    assert_eq!(body["modelVersion"], "gemini-2.5-pro");
    assert_eq!(
        body["candidates"][0]["content"]["parts"][0]["text"],
        "hello"
    );

    // The real key went upstream as x-goog-api-key; the placeholder never left.
    let captured = captured.lock().unwrap();
    assert_eq!(
        captured.last().map(|(k, v)| (k.as_str(), v.as_str())),
        Some(("x-goog-api-key", REAL_KEY))
    );
    drop(captured);

    // usageMetadata metered into SQLite, attributed to the gemini agent, and
    // priced off the model the path named (the body carries none).
    let totals = state
        .store
        .usage_totals(Some("gemini"), None, None)
        .unwrap();
    assert_eq!(totals.requests, 1);
    assert_eq!(totals.input_tokens, 88);
    assert_eq!(totals.output_tokens, 31);
    assert_eq!(totals.cache_read_tokens, 12);

    let by_provider = state
        .store
        .usage_by_provider(Some("gemini"), None, None)
        .unwrap();
    assert_eq!(by_provider.len(), 1);
    assert_eq!(by_provider[0].provider_id.as_deref(), Some("p-gem"));
}

/// Spawn a mock Gemini upstream on 127.0.0.1:0 (`{model}:{method}` segment).
async fn mock_gemini(response: MockReply) -> (String, Captured) {
    let captured: Captured = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/v1beta/models/{model_method}",
            post(
                move |AxumState(c): AxumState<Captured>, headers: HeaderMap| {
                    let reply = response.clone();
                    async move {
                        capture(&c, &headers, "x-goog-api-key");
                        mock_response(&reply)
                    }
                },
            ),
        )
        .with_state(captured.clone());
    (spawn(app).await, captured)
}

/// A foreign key on the Anthropic path is refused for the same reason as the
/// OpenAI one: the fallback attributed it to claude and forwarded it.
#[tokio::test]
async fn unknown_key_on_anthropic_path_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (upstream_url, captured) = mock_anthropic(MockReply::Json(json!({"id": "x"}))).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("sk-some-foreign-key"),
        r#"{"model":"m"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    assert!(captured.lock().unwrap().is_empty());
    let totals = state.store.usage_totals(None, None, None).unwrap();
    assert_eq!(totals.requests, 0);
}

/// A completed non-streaming request lands a full request_logs row: metadata,
/// redacted headers, usage tokens, and both bodies via the detail view.
#[tokio::test]
async fn request_log_captures_bodies_and_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let upstream_body = json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-4-5",
        "content": [{"type": "text", "text": "hello"}],
        "usage": {"input_tokens": 2095, "output_tokens": 503,
                  "cache_creation_input_tokens": 2095, "cache_read_input_tokens": 0}
    });
    let (upstream_url, _captured) = mock_anthropic(MockReply::Json(upstream_body.clone())).await;

    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let request_body = r#"{"model":"claude-sonnet-4-5","stream":false,"messages":[]}"#;
    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        request_body,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let response_bytes = response_body(response).await;

    let (rows, total) = state
        .store
        .list_request_logs(1, 10, RequestLogFilter::default())
        .unwrap();
    assert_eq!(total, 1);
    let row = &rows[0];
    assert_eq!(row.method, "POST");
    assert_eq!(row.path, "/v1/messages");
    assert_eq!(row.agent.as_deref(), Some("claude"));
    assert_eq!(row.attribution.as_deref(), Some("key"));
    assert_eq!(row.provider_id.as_deref(), Some("p-ant"));
    assert_eq!(row.model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(row.status_code, 200);
    assert_eq!(row.error_kind, None);
    assert!(!row.is_streaming);
    assert_eq!(row.input_tokens, 2095);
    assert_eq!(row.output_tokens, 503);
    assert_eq!(row.cache_creation_tokens, 2095);
    assert!(row.latency_ms.is_some());

    // Headers are redacted: neither the placeholder nor the real key appears.
    let req_headers = row.request_headers.as_deref().unwrap();
    assert!(!req_headers.contains("kw-ag-claude-test"));
    assert!(!req_headers.contains(REAL_KEY));
    assert!(row
        .response_headers
        .as_deref()
        .unwrap()
        .contains("application/json"));

    // Bodies round-trip through the detail view (client saw the upstream body).
    let client_value: Value = serde_json::from_slice(&response_bytes).unwrap();
    assert_eq!(client_value, upstream_body);
    let detail = state.store.get_request_log(row.id).unwrap().unwrap();
    let stored: Value = serde_json::from_str(detail.response_body.as_deref().unwrap()).unwrap();
    assert_eq!(stored, upstream_body);
    assert_eq!(detail.request_body.as_deref(), Some(request_body));
    assert_eq!(detail.entry.request_size, request_body.len() as i64);
    assert_eq!(detail.entry.response_size, response_bytes.len() as i64);
    assert!(!row.truncated);
}

/// Requests that fail before/at forwarding still land request_logs rows with
/// error metadata and captured request bodies; the usage table is untouched.
#[tokio::test]
async fn request_log_records_failures_without_usage() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    // codex (OpenAI inbound) bound to an Anthropic provider: protocol mismatch.
    let (upstream_url, _captured) = mock_anthropic(MockReply::Json(json!({"ok": true}))).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("codex", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-codex-test", "codex")
        .unwrap();
    // Registered, but no binding: identified, with nothing to route to.
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    // A path with no Anthropic shape to convert: the mismatch this log is about.
    let response = post_json(
        &app,
        "/v1/completions",
        Some("kw-ag-codex-test"),
        r#"{"model":"m"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);

    // A key the gateway did not mint: refused, without touching any provider
    // and without guessing an agent from the path.
    let response = post_json(&app, "/v1/messages", Some("sk-foreign"), r#"{"model":"m"}"#).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // A key it did mint, for an agent with no binding: 503, also untouched.
    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"m"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Paths with no route at all hit the axum fallback and are audited too.
    let response = post_json(&app, "/v1/nope", None, r#"{}"#).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let (rows, total) = state
        .store
        .list_request_logs(1, 10, RequestLogFilter::default())
        .unwrap();
    assert_eq!(total, 4);
    let unknown = rows.iter().find(|r| r.path == "/v1/nope").unwrap();
    assert_eq!(unknown.status_code, 404);
    assert_eq!(unknown.error_kind.as_deref(), Some("unsupported_path"));
    assert_eq!(unknown.agent, None);

    let mismatch = rows.iter().find(|r| r.status_code == 502).unwrap();
    assert_eq!(mismatch.error_kind.as_deref(), Some("protocol_mismatch"));
    assert_eq!(mismatch.agent.as_deref(), Some("codex"));
    assert_eq!(mismatch.provider_id.as_deref(), Some("p-ant"));

    let refused = rows.iter().find(|r| r.status_code == 401).unwrap();
    assert_eq!(refused.error_kind.as_deref(), Some("unauthorized"));
    assert_eq!(refused.agent, None);

    let unbound = rows.iter().find(|r| r.status_code == 503).unwrap();
    assert_eq!(unbound.error_kind.as_deref(), Some("no_provider_bound"));
    assert_eq!(unbound.agent.as_deref(), Some("claude"));

    // Usage metering semantics unchanged: failed requests are not usage.
    let totals = state.store.usage_totals(None, None, None).unwrap();
    assert_eq!(totals.requests, 0);

    // Request bodies are captured even for failed requests.
    let detail = state.store.get_request_log(mismatch.id).unwrap().unwrap();
    assert!(detail.request_body.is_some());
}

/// With log capture disabled, no request_logs rows are written while usage
/// metering continues unchanged.
#[tokio::test]
async fn request_log_disabled_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    store
        .save_log_config(&LogConfig {
            enabled: false,
            retain_days: Some(30),
            max_body_bytes: Some(4 * 1024 * 1024),
        })
        .unwrap();

    let (upstream_url, _captured) = mock_anthropic(MockReply::Json(json!({"id": "x"}))).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"m","stream":false,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let (_, total) = state
        .store
        .list_request_logs(1, 10, RequestLogFilter::default())
        .unwrap();
    assert_eq!(total, 0);

    let totals = state
        .store
        .usage_totals(Some("claude"), None, None)
        .unwrap();
    assert_eq!(totals.requests, 1);
}

/// The SSE capture records the client-visible stream: byte-exact body,
/// streaming flag, first-token latency, and the metered usage.
#[tokio::test]
async fn request_log_captures_client_visible_sse_stream() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let chunks = vec![
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":25,\"output_tokens\":1,\"cache_read_input_tokens\":11,\"cache_creation_input_tokens\":3}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":171}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    ];
    let (upstream_url, _captured) = mock_anthropic(MockReply::Sse(chunks.clone())).await;

    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","stream":true,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_body(response).await;
    let expected: String = chunks.concat();
    assert_eq!(String::from_utf8(body.to_vec()).unwrap(), expected);

    let rows = wait_for_log(&state, 1).await;
    let row = &rows[0];
    assert!(row.is_streaming);
    assert_eq!(row.status_code, 200);
    assert!(row.first_token_ms.is_some());
    assert_eq!(row.input_tokens, 25);
    assert_eq!(row.output_tokens, 171);
    assert!(row
        .response_headers
        .as_deref()
        .unwrap()
        .contains("text/event-stream"));

    // The stored body is exactly what the client observed.
    let detail = state.store.get_request_log(row.id).unwrap().unwrap();
    assert_eq!(detail.response_body.as_deref(), Some(expected.as_str()));
}

/// A credential in the query string is a shape real providers use (`?key=`),
/// and the failure path is the one that quotes the URL back: the
/// metadata column stores the redacted query, and `error_message` must not put
/// the raw one back. The upstream here is a closed port, so the row is written
/// by `persist_failure` through `SendFailure::message`.
#[tokio::test]
async fn query_credentials_are_redacted_in_the_log_and_the_error_message() {
    const SECRET: &str = "AIzaSyLiveKeyDoNotStore";

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    // Port 1 on loopback: nothing listens, so the send fails immediately.
    store
        .insert_provider(&provider(
            "p-ant",
            Protocol::Anthropic,
            "http://127.0.0.1:1".into(),
        ))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        &format!("/v1/messages?key={SECRET}&model=x"),
        Some("kw-ag-claude-test"),
        r#"{"model":"m"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let client_saw = String::from_utf8_lossy(&response_body(response).await).to_string();
    assert!(
        !client_saw.contains(SECRET),
        "leaked to the client: {client_saw}"
    );

    let (rows, _) = state
        .store
        .list_request_logs(1, 10, RequestLogFilter::default())
        .unwrap();
    let row = rows.first().expect("the failure is audited");
    assert_eq!(
        row.query.as_deref(),
        Some("key=[REDACTED]&model=x"),
        "the stored query keeps its names and loses its value"
    );
    let message = row.error_message.as_deref().expect("a failure message");
    assert!(
        !message.contains(SECRET),
        "leaked into error_message: {message}"
    );
    assert!(message.contains("key=[REDACTED]"), "{message}");
}

/// A PDF on the conversion path is refused, not dropped. The document block used
/// to fall through the converter's catch-all, so the upstream was asked to
/// summarise text without the file — and answered. A confident answer about a
/// document the model never saw is worse than a refusal the caller can act on.
#[tokio::test]
async fn a_document_on_the_conversion_path_is_refused_not_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (upstream_url, hits, _) =
        mock_openai_capturing_body(MockReply::Json(json!({"ok": true}))).await;
    store
        .insert_provider(&provider("p-oai", Protocol::OpenAI, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-oai", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","max_tokens":128,"messages":[{"role":"user","content":[
            {"type":"text","text":"summarise this"},
            {"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"JVBERi0="}}
        ]}]}"#,
    )
    .await;

    // 422: the request is the problem, and no upstream was asked.
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = String::from_utf8_lossy(&response_body(response).await).to_string();
    assert!(
        body.contains("document"),
        "the refusal names what could not be carried across: {body}"
    );
    assert!(
        hits.lock().unwrap().is_empty(),
        "nothing was sent: the answer would have been about the text alone"
    );

    // And the row keeps the reason, not a summary of it.
    let rows = wait_for_log(&state, 1).await;
    let row = rows.first().expect("the refusal is logged");
    assert_eq!(row.error_kind.as_deref(), Some("conversion_failed"));
    assert!(
        row.error_message
            .as_deref()
            .unwrap_or_default()
            .contains("document"),
        "the log says which block: {:?}",
        row.error_message
    );
}

/// An agent's own ceiling stops the request before a provider is chosen, and it
/// holds under `single` — the default strategy, and the one that otherwise opts
/// out of every provider-level ceiling. Reaching the provider anyway would mean
/// the limit only applies to people who chose a non-default strategy.
#[tokio::test]
async fn an_agent_over_its_own_limit_never_reaches_a_provider() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (upstream_url, hits) = mock_anthropic(MockReply::Json(json!({"ok": true}))).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    store
        .upsert_strategy("claude", StrategyType::Single, None)
        .unwrap();
    // A ceiling of one request a day, with the day's one request already spent.
    let now = now_rfc3339();
    store
        .replace_agent_limits(
            "claude",
            &[kiwanod::store::AgentLimit {
                agent: "claude".into(),
                period: "day".into(),
                period_limit: 1.0,
                limit_unit: None,
                created_at: now.clone(),
                updated_at: now.clone(),
            }],
        )
        .unwrap();
    store
        .record_usage(&kiwanod::store::UsageRecord {
            ts: now,
            agent: "claude".into(),
            provider_id: Some("p-ant".into()),
            client_key_id: None,
            model: Some("m".into()),
            input_tokens: 1,
            output_tokens: 1,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            latency_ms: Some(1),
            status: "ok".into(),
            cost: None,
            cost_currency: None,
            cost_off_peak: None,
            project: None,
            session_id: None,
            import_key: None,
            imported_from: None,
            upstream_key: None,
        })
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    // The snapshot the routing path reads, as the evaluation task would publish it.
    state.set_limits(kiwanod::limits::evaluate(&state.store));
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"m"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        hits.lock().unwrap().is_empty(),
        "the limit is checked before a provider is chosen, not after"
    );

    let body = String::from_utf8_lossy(&response_body(response).await).to_string();
    assert!(
        body.contains("over its own limit"),
        "the refusal says whose limit it is: {body}"
    );

    // Its own kind, so a reader can tell the agent's ceiling from a provider's.
    let rows = wait_for_log(&state, 1).await;
    assert_eq!(
        rows.first().and_then(|r| r.error_kind.as_deref()),
        Some("agent_over_limit")
    );

    // Raise the ceiling and the same request goes through: the gate is the limit
    // being reached, not the presence of one.
    state
        .store
        .replace_agent_limits(
            "claude",
            &[kiwanod::store::AgentLimit {
                agent: "claude".into(),
                period: "day".into(),
                period_limit: 100.0,
                limit_unit: None,
                created_at: now_rfc3339(),
                updated_at: now_rfc3339(),
            }],
        )
        .unwrap();
    state.set_limits(kiwanod::limits::evaluate(&state.store));

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"m"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!hits.lock().unwrap().is_empty(), "and now it is asked");
}

/// A non-streaming response is held whole — metered, logged, and on the
/// conversion path rewritten — so it has a ceiling. Past it the request fails
/// with a message that says which limit it hit, rather than being buffered at
/// whatever size the upstream felt like.
#[tokio::test]
async fn an_oversize_non_streaming_response_is_refused_not_buffered() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    // Just past the 16 MiB cap.
    let (upstream_url, _) = mock_anthropic(MockReply::BigNonStreaming(17 * 1024 * 1024)).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"m"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = String::from_utf8_lossy(&response_body(response).await).to_string();
    assert!(
        body.contains("cap"),
        "the client is told which limit: {body}"
    );
    assert!(
        body.len() < 1024,
        "and is not handed the 17 MiB it was refused"
    );

    // Its own error kind: nothing is wrong with the upstream, the answer is just
    // bigger than this gateway will hold.
    let rows = wait_for_log(&state, 1).await;
    assert_eq!(
        rows.first().and_then(|r| r.error_kind.as_deref()),
        Some("response_too_large")
    );
}

/// Liveness and metrics are the only data-plane paths served without a
/// placeholder key, so what matters most is what they do *not* touch: no log row,
/// no usage row, nothing an agent would notice.
#[tokio::test]
async fn health_and_metrics_answer_without_a_key_and_leave_no_trace() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let (upstream_url, _) = mock_anthropic(MockReply::Json(json!({"ok": true}))).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["routed_agents"], 1);
    assert_eq!(body["store"], "ok");

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/plain"),
        "a scraper parses this by content type"
    );
    let text = String::from_utf8_lossy(&response_body(response).await).to_string();
    assert!(text.contains("kiwano_up 1"), "{text}");
    // No token configured: `/metrics` answers any local process, but the
    // per-agent labels are redacted (KIW-PRIV-001) — the series exists to
    // aggregate, it just does not name the agent.
    assert!(
        text.contains("kiwano_route_candidates{agent=\"") && !text.contains("agent=\"claude\""),
        "{text}"
    );

    // A scrape is not a request an agent made.
    let (_, total) = state
        .store
        .list_request_logs(1, 10, RequestLogFilter::default())
        .unwrap();
    assert_eq!(total, 0, "neither endpoint is audited as an agent request");
    assert_eq!(
        state.store.usage_totals(None, None, None).unwrap().requests,
        0,
        "nor metered"
    );
}

/// A stream that goes silent is abandoned at the idle limit, and the client is
/// told why in the dialect it is speaking — instead of holding the socket until
/// its own read timeout fires. The row records the reason too, so a stream that
/// died mid-flight does not look like a short but healthy response.
#[tokio::test]
async fn a_stalled_stream_is_abandoned_and_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    // One second of silence is a stall. The gateway reads this at startup and on
    // /reload, which is what makes it a setting rather than a constant.
    store
        .save_stream_timeouts(&kiwanod::store::StreamTimeouts {
            first_byte_secs: 0,
            idle_secs: 1,
        })
        .unwrap();

    let (upstream_url, _) = mock_anthropic(MockReply::SseThenStall(vec![
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\"}\n\n",
    ]))
    .await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"m","stream":true}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // The wait is what the limit bounds, so the client sees the stream end —
    // with the event that explains it, not with a silent truncation.
    let body = String::from_utf8_lossy(&response_body(response).await).to_string();
    assert!(body.contains("content_block_delta"), "{body}");
    assert!(body.contains("event: error"), "the client is told: {body}");
    assert!(body.contains("stream_timeout"), "{body}");

    // The row is written by the async stream recorder, so it lands just after
    // the client's view of the stream ends.
    let rows = wait_for_log(&state, 1).await;
    let row = rows.first().expect("the stream is logged");
    assert_eq!(row.error_kind.as_deref(), Some("stream_timeout"));
    assert!(row.is_streaming);

    // The metered row lands beside the log one, and its status column is
    // constrained to ok/error — an abandoned stream used to write
    // `"stream_timeout"` there and fail the CHECK, dropping the row silently.
    let mut metered = 0;
    for _ in 0..60 {
        metered = state.store.usage_totals(None, None, None).unwrap().requests;
        if metered >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        metered, 1,
        "an abandoned stream is still a metered request — its usage row must land"
    );
}

/// A failing primary is replayed against the next candidate: the client asks
/// once and is owed one answer, not the failure the first provider had in store.
#[tokio::test]
async fn a_failing_primary_is_replayed_against_the_next_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (primary_url, primary_hits) =
        mock_anthropic(MockReply::Status(StatusCode::TOO_MANY_REQUESTS)).await;
    let (backup_url, backup_hits) = mock_anthropic(MockReply::Json(json!({
        "served_by": "backup",
        "usage": {"input_tokens": 7, "output_tokens": 3}
    })))
    .await;
    store
        .insert_provider(&provider("p-a", Protocol::Anthropic, primary_url))
        .unwrap();
    store
        .insert_provider(&provider("p-b", Protocol::Anthropic, backup_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-a", 0)).unwrap();
    store.upsert_binding(&bind("claude", "p-b", 1)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    // Failover is what makes the backup a fallback at all; the `single` case
    // below is the other half of that rule.
    store
        .upsert_strategy("claude", StrategyType::Failover, None)
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"m"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8_lossy(&response_body(response).await).to_string();
    assert!(
        body.contains("backup"),
        "the client sees the backup's answer: {body}"
    );

    assert!(
        !primary_hits.lock().unwrap().is_empty(),
        "the primary was asked first"
    );
    assert!(
        !backup_hits.lock().unwrap().is_empty(),
        "and the backup is who answered"
    );

    // Two rows for one client request — the attempt that failed and the one that
    // answered. That pair is how a flaking primary becomes visible at all.
    let (rows, total) = state
        .store
        .list_request_logs(1, 10, RequestLogFilter::default())
        .unwrap();
    assert_eq!(total, 2, "both attempts are in the log");
    let failed = rows
        .iter()
        .find(|r| r.provider_id.as_deref() == Some("p-a"))
        .expect("the failed attempt is logged");
    assert_eq!(failed.status_code, 429);
    let served = rows
        .iter()
        .find(|r| r.provider_id.as_deref() == Some("p-b"))
        .expect("the serving attempt is logged");
    assert_eq!(served.status_code, 200);

    // Tokens come only from the attempt that answered. `usage.requests` counts
    // upstream responses, and that is unchanged by failover — a 429 from a lone
    // provider already produced a row before any of this existed — so the pair
    // reads as two attempts, one of them empty and one of them the real work.
    let refused = state.store.usage_totals(None, Some("p-a"), None).unwrap();
    assert_eq!(refused.requests, 1, "the attempt is visible");
    assert_eq!(refused.input_tokens, 0, "but it generated nothing");
    assert_eq!(refused.output_tokens, 0);
    let served_totals = state.store.usage_totals(None, Some("p-b"), None).unwrap();
    assert_eq!(served_totals.requests, 1);
    assert_eq!(
        served_totals.input_tokens, 7,
        "the answer is what is billed"
    );
    assert_eq!(served_totals.output_tokens, 3);
}

/// `single` means exactly what it says: the backup is bound but is not a
/// fallback, so it is never asked — not by selection, not by replay. Choosing a
/// strategy that offers a fallback is what buys one.
#[tokio::test]
async fn a_single_strategy_never_replays_against_the_backup() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (primary_url, _) = mock_anthropic(MockReply::Status(StatusCode::TOO_MANY_REQUESTS)).await;
    let (backup_url, backup_hits) =
        mock_anthropic(MockReply::Json(json!({"served_by": "backup"}))).await;
    store
        .insert_provider(&provider("p-a", Protocol::Anthropic, primary_url))
        .unwrap();
    store
        .insert_provider(&provider("p-b", Protocol::Anthropic, backup_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-a", 0)).unwrap();
    store.upsert_binding(&bind("claude", "p-b", 1)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    store
        .upsert_strategy("claude", StrategyType::Single, None)
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"m"}"#,
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "the client sees the provider it was bound to"
    );
    assert!(
        backup_hits.lock().unwrap().is_empty(),
        "the bound-but-not-a-fallback provider is never asked"
    );
}

/// A key the provider keeps refusing is asked every time, and the refusal
/// reaches the client as the upstream's own 401 — never as a gateway-invented
/// refusal that a client would read as "try again".
///
/// This used to be a breaker test: two 401s opened a circuit and the third
/// request was answered from memory. Nothing is remembered now, so the third
/// request really is sent, and the 401 the client sees is the vendor's.
#[tokio::test]
async fn a_refused_key_is_asked_again_and_the_401_is_the_upstreams_own() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    let (upstream_url, hits) = mock_anthropic(MockReply::Status(StatusCode::UNAUTHORIZED)).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    for _ in 0..3 {
        let response = post_json(
            &app,
            "/v1/messages",
            Some("kw-ag-claude-test"),
            r#"{"model":"m"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(
        hits.lock().unwrap().len(),
        3,
        "every request reached the upstream; no refusal was served from memory"
    );

    // Audited as the upstream's answer, not as a gateway refusal.
    let (rows, _) = state
        .store
        .list_request_logs(1, 10, RequestLogFilter::default())
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter()
            .all(|r| r.error_kind.as_deref() != Some("circuit_open")),
        "nothing refuses the request gateway-side: {rows:?}"
    );
}

/// KIW-PRIV-001: `/metrics` outside the key gate, but the identifiers in its
/// labels are redacted when no token is configured, and configuring one
/// (`with_metrics_token`, whence `KIWANO_METRICS_TOKEN`) gates the endpoint
/// with `Authorization: Bearer` while unredacting the labels.
mod metrics_auth {
    use super::*;

    async fn gateway_router(token: Option<String>) -> Router {
        let store = Store::open_in_memory().unwrap();
        store
            .insert_provider(&provider(
                "p-ant",
                Protocol::Anthropic,
                "http://127.0.0.1:9".into(),
            ))
            .unwrap();
        store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
        let state = Arc::new(GatewayState::new(store).unwrap().with_metrics_token(token));
        data_plane_router(state)
    }

    async fn scrape(app: Router, auth: Option<&str>) -> (StatusCode, String) {
        let mut builder = Request::builder().uri("/metrics");
        if let Some(token) = auth {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let res = app
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn open_without_token_redacts_agent_labels() {
        let app = gateway_router(None).await;
        let (status, body) = scrape(app, None).await;
        assert_eq!(status, StatusCode::OK);
        // A per-agent series exists to aggregate...
        assert!(body.contains("kiwano_route_candidates{agent=\""));
        // ...but it does not name the agent.
        assert!(!body.contains("agent=\"claude\""));
        assert!(!body.contains("}claude"));
    }

    #[tokio::test]
    async fn configured_token_gates_and_unredacts() {
        let app = gateway_router(Some("s3cret-token".into())).await;

        let (status, _) = scrape(app.clone(), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, _) = scrape(app.clone(), Some("wrong")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, body) = scrape(app, Some("s3cret-token")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("agent=\"claude\""));
    }
}

// ── Compat shim: the native passthrough path's request sanitization ──

/// Raw upstream request bodies, captured byte-exact: the shim's "untouched
/// means untouched" promise is about bytes, and a `Value` capture would
/// re-serialize away the very property under test.
type CapturedRawBodies = Arc<Mutex<Vec<Bytes>>>;

/// Spawn a mock Anthropic upstream that records every request body it gets,
/// byte-exact, on both `/v1/messages` and `/v1/messages/count_tokens` — the
/// shim runs on the latter too, and the tests hold it to that.
async fn mock_anthropic_capturing_body(
    response: MockReply,
) -> (String, Captured, CapturedRawBodies) {
    let captured: Captured = Arc::new(Mutex::new(Vec::new()));
    let bodies: CapturedRawBodies = Arc::new(Mutex::new(Vec::new()));
    let (reply_messages, reply_count) = (response.clone(), response);
    let app = Router::new()
        .route(
            "/v1/messages",
            post(
                move |AxumState((c, b)): AxumState<(Captured, CapturedRawBodies)>,
                      headers: HeaderMap,
                      body: Bytes| {
                    let reply = reply_messages;
                    async move {
                        capture(&c, &headers, "x-api-key");
                        b.lock().unwrap().push(body);
                        mock_response(&reply)
                    }
                },
            ),
        )
        .route(
            "/v1/messages/count_tokens",
            post(
                move |AxumState((c, b)): AxumState<(Captured, CapturedRawBodies)>,
                      headers: HeaderMap,
                      body: Bytes| {
                    let reply = reply_count;
                    async move {
                        capture(&c, &headers, "x-api-key");
                        b.lock().unwrap().push(body);
                        mock_response(&reply)
                    }
                },
            ),
        )
        .with_state((captured.clone(), bodies.clone()));
    (spawn(app).await, captured, bodies)
}

fn raw_body(bodies: &CapturedRawBodies) -> Bytes {
    let raw = bodies.lock().unwrap();
    assert!(!raw.is_empty(), "the upstream received no body");
    raw[0].clone()
}

fn parsed_body(bodies: &CapturedRawBodies) -> Value {
    serde_json::from_slice(&raw_body(bodies)).unwrap()
}

/// R1 (#2693): Claude Code's `thinking: adaptive` never reaches an
/// anthropic-native upstream, and the request log row explains the delta.
#[tokio::test]
async fn the_shim_strips_adaptive_thinking_and_records_what_it_did() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let (url, _captured, bodies) = mock_anthropic_capturing_body(MockReply::Json(json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "ok"}],
        "usage": {"input_tokens": 1, "output_tokens": 1}
    })))
    .await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","thinking":{"type":"adaptive","budget_tokens":2048},"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let upstream_body = parsed_body(&bodies);
    assert!(
        upstream_body.get("thinking").is_none(),
        "the upstream never sees the parameter it cannot parse: {upstream_body}"
    );
    let rows = wait_for_log(&state, 1).await;
    assert_eq!(
        rows[0].request_notes.as_deref(),
        Some("thinking: removed unsupported type \"adaptive\"")
    );
}

/// R2 (#3216): history produced under one provider is replayed against
/// another; the blocks the new upstream cannot verify go, and the log says so.
/// The credential detector's read of a request reaches the row's note. The
/// redactor has no value to match here — this token belongs to nobody on this
/// machine — which is exactly the gap the detector fills.
#[tokio::test]
async fn the_credential_detector_notes_what_is_leaving() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let (url, _captured, _bodies) = mock_anthropic_capturing_body(MockReply::Json(json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "ok"}],
        "usage": {"input_tokens": 1, "output_tokens": 1}
    })))
    .await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"here: ghp_abcdefghijklmnopqrstuvwxyz"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let rows = wait_for_log(&state, 1).await;
    let notes = rows[0].request_notes.as_deref().expect("a note");
    // The rule and the count, and not the token: the body is stored anyway, and
    // a note that repeated it would be a second copy of what it warns about.
    assert_eq!(notes, "dlp: github-token \u{d7}1", "{notes}");
}

/// A request can trip both sources at once, and neither may erase the other:
/// the compose in `forward` replaces what used to be a plain assignment.
#[tokio::test]
async fn a_finding_and_a_shim_rewrite_share_the_note() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let (url, _captured, _bodies) = mock_anthropic_capturing_body(MockReply::Json(json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "ok"}],
        "usage": {"input_tokens": 1, "output_tokens": 1}
    })))
    .await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    // The shim rewrites the thinking parameter and the detector sees the token.
    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","thinking":{"type":"adaptive","budget_tokens":2048},"messages":[{"role":"user","content":"here: ghp_abcdefghijklmnopqrstuvwxyz"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let rows = wait_for_log(&state, 1).await;
    let notes = rows[0].request_notes.as_deref().expect("a note");
    assert!(notes.contains("dlp: github-token"), "{notes}");
    assert!(
        notes.contains("thinking: removed unsupported type"),
        "{notes}"
    );
    // The finding reads first: what left the machine outranks what was rewritten
    // on the way.
    assert!(notes.starts_with("dlp: github-token"), "{notes}");
}

#[tokio::test]
async fn the_shim_strips_thinking_history_once_thinking_is_not_requested() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let (url, _captured, bodies) = mock_anthropic_capturing_body(MockReply::Json(json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "ok"}],
        "usage": {"input_tokens": 1, "output_tokens": 1}
    })))
    .await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","thinking":{"type":"disabled"},"messages":[
            {"role":"user","content":"go"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"hmm","signature":"sig"},
                {"type":"text","text":"done"}]}
        ]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let upstream_body = parsed_body(&bodies);
    let content = upstream_body["messages"][1]["content"].as_array().unwrap();
    assert!(
        content.iter().all(|b| b["type"] != "thinking"),
        "the new upstream gets history it can parse: {upstream_body}"
    );
    let rows = wait_for_log(&state, 1).await;
    let notes = rows[0].request_notes.as_deref().unwrap_or_default();
    assert!(notes.contains("assistant history: removed 1 thinking/redacted_thinking block(s)"));
}

/// R3 (#5327): Codex's `null` tool schema reaches an OpenAI-native upstream
/// as a minimal object schema instead.
#[tokio::test]
async fn the_shim_fills_a_null_tool_schema_for_openai_native() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let (url, _captured, bodies) = mock_openai_capturing_body(MockReply::Json(json!({
        "id": "chatcmpl_1",
        "choices": [{"message": {"role": "assistant", "content": "ok"}}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1}
    })))
    .await;
    store
        .insert_provider(&provider("p-oai", Protocol::OpenAI, url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-oai", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/chat/completions",
        Some("kw-ag-claude-test"),
        r#"{"model":"deepseek-chat","tools":[{"type":"function","function":{"name":"automation_update","parameters":null}}],"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let upstream_body = bodies.lock().unwrap()[0].clone();
    assert_eq!(
        upstream_body["tools"][0]["function"]["parameters"]["type"],
        "object"
    );
    let rows = wait_for_log(&state, 1).await;
    let notes = rows[0].request_notes.as_deref().unwrap_or_default();
    assert!(notes.contains(
        "tool \"automation_update\": null parameters schema replaced with an empty object schema"
    ));
}

/// The switch is the escape hatch: off means the shim never ran, and the
/// upstream gets the client's request down to the byte.
#[tokio::test]
async fn with_the_shim_off_the_body_is_forwarded_exactly_as_sent() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let (url, _captured, bodies) = mock_anthropic_capturing_body(MockReply::Json(json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "ok"}],
        "usage": {"input_tokens": 1, "output_tokens": 1}
    })))
    .await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    // Off before the state snapshots its config — `new` is the read.
    store
        .save_compat_shim_config(&kiwanod::store::CompatShimConfig { enabled: false })
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let client_body = r#"{"model":"claude-sonnet-4-5","thinking":{"type":"adaptive"},"messages":[{"role":"user","content":"hi"}]}"#;
    let response = post_json(&app, "/v1/messages", Some("kw-ag-claude-test"), client_body).await;
    assert_eq!(response.status(), StatusCode::OK);

    assert_eq!(
        raw_body(&bodies),
        Bytes::from_static(client_body.as_bytes()),
        "shim off: the upstream sees the client's exact bytes"
    );
    let rows = wait_for_log(&state, 1).await;
    assert_eq!(rows[0].request_notes, None);
}

/// Default on, but a body with nothing to sanitize must not be re-serialized:
/// upstream prompt caches key on the exact prefix.
#[tokio::test]
async fn a_body_with_nothing_to_sanitize_is_forwarded_byte_identical() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let (url, _captured, bodies) = mock_anthropic_capturing_body(MockReply::Json(json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "ok"}],
        "usage": {"input_tokens": 1, "output_tokens": 1}
    })))
    .await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let client_body =
        r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}]}"#;
    let response = post_json(&app, "/v1/messages", Some("kw-ag-claude-test"), client_body).await;
    assert_eq!(response.status(), StatusCode::OK);

    assert_eq!(
        raw_body(&bodies),
        Bytes::from_static(client_body.as_bytes())
    );
    let rows = wait_for_log(&state, 1).await;
    assert_eq!(rows[0].request_notes, None);
}

/// Failover replays the pristine client body through `forward()` per
/// candidate, so each upstream gets the same sanitized shape — and each
/// attempt's log row carries the same explanation.
#[tokio::test]
async fn failover_replays_the_sanitized_body_and_notes_both_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let (primary_url, _primary_hits, primary_bodies) =
        mock_anthropic_capturing_body(MockReply::Status(StatusCode::TOO_MANY_REQUESTS)).await;
    let (backup_url, _backup_hits, backup_bodies) =
        mock_anthropic_capturing_body(MockReply::Json(json!({
            "served_by": "backup",
            "usage": {"input_tokens": 7, "output_tokens": 3}
        })))
        .await;
    store
        .insert_provider(&provider("p-a", Protocol::Anthropic, primary_url))
        .unwrap();
    store
        .insert_provider(&provider("p-b", Protocol::Anthropic, backup_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-a", 0)).unwrap();
    store.upsert_binding(&bind("claude", "p-b", 1)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    store
        .upsert_strategy("claude", StrategyType::Failover, None)
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"m","thinking":{"type":"adaptive"},"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // Both upstreams were asked, both saw the same sanitized body.
    let primary = parsed_body(&primary_bodies);
    let backup = parsed_body(&backup_bodies);
    assert!(primary.get("thinking").is_none());
    assert_eq!(
        primary, backup,
        "the replay carries the same sanitized shape"
    );

    let rows = wait_for_log(&state, 2).await;
    assert_eq!(
        total_note(&rows, "p-a"),
        1,
        "the refused attempt explains itself too"
    );
    assert_eq!(total_note(&rows, "p-b"), 1);
}

fn total_note(rows: &[RequestLogEntry], provider_id: &str) -> usize {
    rows.iter()
        .filter(|r| r.provider_id.as_deref() == Some(provider_id))
        .filter(|r| {
            r.request_notes
                .as_deref()
                .map(|n| n.contains("thinking: removed unsupported type \"adaptive\""))
                .unwrap_or(false)
        })
        .count()
}

/// An empty body has nothing to sanitize: the models scrape rides through.
#[tokio::test]
async fn get_models_with_an_empty_body_is_a_noop() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    // The gateway forwards GET /v1/models to the upstream's own path.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route(
                "/v1/models",
                axum::routing::get(|| async { Json(json!({"data": []})) }),
            ),
        )
        .await
    });
    let url = format!("http://{addr}");
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let mut builder = Request::builder().method("GET").uri("/v1/models");
    builder = builder.header("x-api-key", "kw-ag-claude-test");
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8_lossy(&response_body(response).await).to_string();
    assert!(body.contains("data"));
}

/// count_tokens rides the same native path and gets the same treatment: an
/// upstream that rejects thinking blocks rejects them here too.
#[tokio::test]
async fn count_tokens_is_sanitized_like_messages() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let (url, _captured, bodies) = mock_anthropic_capturing_body(MockReply::Json(json!({
        "input_tokens": 42
    })))
    .await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages/count_tokens",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","thinking":{"type":"adaptive"},"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let upstream_body = parsed_body(&bodies);
    assert!(upstream_body.get("thinking").is_none());
    let rows = wait_for_log(&state, 1).await;
    assert!(rows[0]
        .request_notes
        .as_deref()
        .unwrap_or_default()
        .contains("thinking: removed unsupported type \"adaptive\""));
}

/// count_tokens against an OpenAI-only provider cannot be forwarded — there is
/// no such endpoint upstream. The gateway answers locally with an estimate and
/// logs the row as a success, so the context-window check that Claude Code runs
/// before every request is not a per-request error any more. Nothing is
/// metered: no tokens crossed the wire, so no usage row may appear.
#[tokio::test]
async fn count_tokens_is_estimated_for_a_conversion_upstream() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();

    // An Anthropic-path client bound to an OpenAI-protocol provider: the
    // mismatch that used to answer every count_tokens with 502.
    let (url, _captured) = mock_openai(MockReply::Json(json!({
        "id": "chatcmpl-x",
        "object": "chat.completion",
        "choices": [],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    })))
    .await;
    store
        .insert_provider(&provider("p-openai", Protocol::OpenAI, url))
        .unwrap();
    store
        .upsert_binding(&bind("claude", "p-openai", 0))
        .unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let text = "x".repeat(400);
    let body = serde_json::json!({
        "model": "deepseek/deepseek-v4.1-flash",
        "messages": [{ "role": "user", "content": text }],
    });
    let response = post_json(
        &app,
        "/v1/messages/count_tokens",
        Some("kw-ag-claude-test"),
        &serde_json::to_string(&body).unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let answer: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    let count = answer["input_tokens"].as_u64().expect("a token count");
    assert!(count > 0, "the estimate is never zero for a real request");
    assert!(count < 10_000, "an estimate, not a byte count: {count}");

    // The row is a success, and says so: estimated, not metered.
    let rows = wait_for_log(&state, 1).await;
    assert_eq!(rows[0].status_code, 200);
    assert_eq!(rows[0].error_kind, None);
    assert!(rows[0]
        .request_notes
        .as_deref()
        .unwrap_or_default()
        .contains("estimate"));
    let totals = state.store.usage_totals(None, None, None).unwrap();
    assert_eq!(totals.requests, 0, "an estimate is not a billed request");
}

/// The SSE path persists its log row in `SseUsageStream::finish`, a different
/// writer than the buffered one — the notes must survive that handoff.
#[tokio::test]
async fn streaming_requests_carry_the_notes_through_the_sse_path() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let chunks = vec![
        "data: {\"type\":\"message_start\",\"message\":{\"model\":\"m\",\"usage\":{\"input_tokens\":2,\"output_tokens\":1}}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    ];
    let (url, _captured, bodies) = mock_anthropic_capturing_body(MockReply::Sse(chunks)).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"m","stream":true,"thinking":{"type":"adaptive"},"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response_body(response).await;

    let upstream_body = parsed_body(&bodies);
    assert!(upstream_body.get("thinking").is_none());
    let rows = wait_for_log(&state, 1).await;
    assert!(rows[0].is_streaming);
    assert_eq!(
        rows[0].request_notes.as_deref(),
        Some("thinking: removed unsupported type \"adaptive\"")
    );
}

/// A client key that has spent its own window is refused with 429 and a
/// `Retry-After` naming the rest of that window — before the upstream is asked,
/// which is the whole point of a ceiling the gateway can enforce by itself.
#[tokio::test]
async fn a_client_key_over_its_own_ceiling_is_429_with_retry_after() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let upstream = json!({
        "id": "msg_1", "type": "message", "role": "assistant",
        "model": "claude-sonnet-4-5",
        "content": [{"type": "text", "text": "hello"}],
        "usage": {"input_tokens": 10, "output_tokens": 2}
    });
    let (upstream_url, captured) = mock_anthropic(MockReply::Json(upstream)).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();

    // Two keys of one agent: the ceiling is the credential's, so the one that
    // has spent is refused and its sibling is not.
    let spent = store
        .upsert_client_key("kw-ag-claude-spent", "claude")
        .unwrap();
    store
        .upsert_client_key("kw-ag-claude-fresh", "claude")
        .unwrap();
    store
        .replace_client_key_limits(
            &spent,
            &[kiwanod::store::ClientKeyLimit {
                key_id: spent.clone(),
                period: "day".into(),
                period_limit: 1.0,
                limit_unit: Some("requests".into()),
                created_at: now_rfc3339(),
                updated_at: now_rfc3339(),
            }],
        )
        .unwrap();
    // One metered request against that key: at the ceiling, which is over it.
    store
        .record_usage(&kiwanod::store::UsageRecord {
            ts: now_rfc3339(),
            agent: "claude".into(),
            provider_id: Some("p-ant".into()),
            client_key_id: Some(spent.clone()),
            model: None,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            latency_ms: None,
            status: "ok".into(),
            cost: None,
            cost_currency: None,
            cost_off_peak: None,
            project: None,
            session_id: None,
            import_key: None,
            imported_from: None,
            upstream_key: None,
        })
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    // The snapshot is rebuilt on a tick and on every admin write; a test states
    // it outright rather than waiting 30 seconds for the patrol.
    state.reload_routes().unwrap();
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-spent"),
        r#"{"model":"claude-sonnet-4-5","stream":false,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .expect("a ceiling that lifts at a known time says when");
    assert!((1..=86_400).contains(&retry_after), "{retry_after}");
    let body: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    assert_eq!(body["error"]["type"], "client_over_limit");
    assert!(
        captured.lock().unwrap().is_empty(),
        "the upstream is never asked for a request its key refuses"
    );

    // The sibling key, same agent, has its own budget: it is served.
    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-fresh"),
        r#"{"model":"claude-sonnet-4-5","stream":false,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // And the refusal is in the log, with the kind the client was told.
    let rows = wait_for_log(&state, 2).await;
    let refused = rows
        .iter()
        .find(|r| r.error_kind.as_deref() == Some("client_over_limit"))
        .expect("the refusal is a row, not only a response");
    assert_eq!(refused.agent.as_deref(), Some("claude"));
}

/// A model outside a key's allowlist is refused with 403 — not 429, because
/// retrying never helps — and the allowlist does not touch a sibling key.
#[tokio::test]
async fn a_model_outside_a_client_keys_allowlist_is_403() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let upstream = json!({
        "id": "msg_1", "type": "message", "role": "assistant",
        "model": "claude-sonnet-4-5",
        "content": [{"type": "text", "text": "hello"}],
        "usage": {"input_tokens": 10, "output_tokens": 2}
    });
    let (upstream_url, captured) = mock_anthropic(MockReply::Json(upstream)).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();

    let scoped = store
        .upsert_client_key("kw-ag-claude-scoped", "claude")
        .unwrap();
    store
        .upsert_client_key("kw-ag-claude-open", "claude")
        .unwrap();
    store
        .set_client_key_allowlists(&scoped, Some(r#"["claude-haiku-4-5"]"#), None)
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    state.reload_routes().unwrap();
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-scoped"),
        r#"{"model":"claude-sonnet-4-5","stream":false,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    assert_eq!(body["error"]["type"], "model_not_allowed");
    assert!(captured.lock().unwrap().is_empty());

    // The model the list does name is served, and a key with no list is not
    // restricted at all.
    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-scoped"),
        r#"{"model":"claude-haiku-4-5","stream":false,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-open"),
        r#"{"model":"claude-sonnet-4-5","stream":false,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let rows = wait_for_log(&state, 3).await;
    assert!(rows
        .iter()
        .any(|r| r.error_kind.as_deref() == Some("model_not_allowed")));
}

/// A provider outside a key's allowlist is not a candidate: the request goes to
/// the provider the key does allow, on the same failover shape a ceiling uses.
#[tokio::test]
async fn a_provider_outside_a_client_keys_allowlist_is_pruned_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let upstream = json!({
        "id": "msg_1", "type": "message", "role": "assistant",
        "model": "claude-sonnet-4-5",
        "content": [{"type": "text", "text": "hello"}],
        "usage": {"input_tokens": 10, "output_tokens": 2}
    });
    let (allowed_url, allowed_calls) = mock_anthropic(MockReply::Json(upstream.clone())).await;
    let (denied_url, denied_calls) = mock_anthropic(MockReply::Json(upstream)).await;
    store
        .insert_provider(&provider("p-allowed", Protocol::Anthropic, allowed_url))
        .unwrap();
    store
        .insert_provider(&provider("p-denied", Protocol::Anthropic, denied_url))
        .unwrap();
    // The denied provider is the primary.
    store
        .upsert_binding(&bind("claude", "p-denied", 0))
        .unwrap();
    store
        .upsert_binding(&bind("claude", "p-allowed", 1))
        .unwrap();
    // `failover`, because pruning is a *candidate* decision: under `single` the
    // one named provider is the strategy's whole meaning, and a key that
    // excludes it is refused rather than promoted (asserted below).
    store
        .upsert_strategy("claude", StrategyType::Failover, None)
        .unwrap();

    let key = store
        .upsert_client_key("kw-ag-claude-scoped", "claude")
        .unwrap();
    store
        .set_client_key_allowlists(&key, None, Some(r#"["p-allowed"]"#))
        .unwrap();
    // A key whose list names nothing that is bound: refused outright, since no
    // candidate survives the pruning.
    let nowhere = store
        .upsert_client_key("kw-ag-claude-nowhere", "claude")
        .unwrap();
    store
        .set_client_key_allowlists(&nowhere, None, Some(r#"["p-elsewhere"]"#))
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    state.reload_routes().unwrap();
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-scoped"),
        r#"{"model":"claude-sonnet-4-5","stream":false,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        denied_calls.lock().unwrap().is_empty(),
        "a provider the key may not use is never asked"
    );
    assert_eq!(allowed_calls.lock().unwrap().len(), 1);

    // A key whose list names nothing that is bound is refused outright.
    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-nowhere"),
        r#"{"model":"claude-sonnet-4-5","stream":false,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    assert_eq!(body["error"]["type"], "provider_not_allowed");

    // Under `single` the same key is refused rather than served by the backup:
    // "this one provider, no failover" is what the strategy says, and a key that
    // excludes that provider cannot be answered by switching to the one the user
    // deliberately did not make primary.
    state
        .store
        .upsert_strategy("claude", StrategyType::Single, None)
        .unwrap();
    state.reload_routes().unwrap();
    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-scoped"),
        r#"{"model":"claude-sonnet-4-5","stream":false,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

// ── the OpenAI family's two wires (migration v30) ───────────────────────────

/// A `/v1/responses` request against a provider declared as serving only Chat
/// Completions: the request is converted in the adapters sublayer, the answer is
/// converted back, and the meter counts what the client was told.
///
/// This is the cell that used to be silent. Both paths classify as
/// `Protocol::OpenAI`, so a chat-only provider was sent a Responses body it had
/// never heard of and answered 404 on its own — a failure the gateway had no way
/// to explain, because it had no way to notice.
#[tokio::test]
async fn responses_inbound_converts_to_a_chat_only_provider() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let upstream_body = json!({
        "id": "chatcmpl-1", "object": "chat.completion", "model": "gpt-5.5",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "hi from chat"},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 42, "completion_tokens": 7, "total_tokens": 49,
            "prompt_tokens_details": {"cached_tokens": 32}
        }
    });
    let (upstream_url, _captured, bodies) =
        mock_openai_capturing_body(MockReply::Json(upstream_body)).await;

    let mut p = provider("p-chat", Protocol::OpenAI, upstream_url);
    p.openai_wire = OpenAiWire::Chat;
    store.insert_provider(&p).unwrap();
    store.upsert_binding(&bind("codex", "p-chat", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-codex-test", "codex")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/responses",
        Some("kw-ag-codex-test"),
        r#"{"model":"gpt-5.5","instructions":"be brief","input":"hello","max_output_tokens":64,"store":false}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let body: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    assert_eq!(body["object"], "response");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output"][0]["type"], "message");
    assert_eq!(body["output"][0]["content"][0]["type"], "output_text");
    assert_eq!(body["output"][0]["content"][0]["text"], "hi from chat");
    // The usage the meter reads: `input_tokens` stays inclusive of the cache
    // bucket, which is what Chat's `prompt_tokens` means.
    assert_eq!(body["usage"]["input_tokens"], 42);
    assert_eq!(body["usage"]["output_tokens"], 7);
    assert_eq!(body["usage"]["input_tokens_details"]["cached_tokens"], 32);

    // The upstream got a Chat request: `instructions` became a system message,
    // `input` a user message, and `max_output_tokens` is `max_tokens`.
    let sent: Vec<Value> = bodies.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["max_tokens"], 64);
    assert_eq!(sent[0]["messages"][0]["role"], "system");
    assert_eq!(sent[0]["messages"][0]["content"], "be brief");
    assert_eq!(sent[0]["messages"][1]["role"], "user");
    assert_eq!(sent[0]["messages"][1]["content"], "hello");

    let totals = wait_for_usage(&state, "codex", 1).await;
    assert_eq!(totals.input_tokens, 42);
    assert_eq!(totals.output_tokens, 7);
    assert_eq!(totals.cache_read_tokens, 32);
}

/// The same conversion, streaming: the client gets the Responses event sequence
/// and the metering scanner reads the `response.completed` event it already
/// understands.
#[tokio::test]
async fn responses_inbound_converts_a_chat_sse_stream_to_responses_events() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let (upstream_url, _captured, _bodies) = mock_openai_capturing_body(MockReply::Sse(vec![
        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-5.5\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"he\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-5.5\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"llo\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-5.5\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-5.5\",\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":2,\"total_tokens\":13}}\n\n",
        "data: [DONE]\n\n",
    ]))
    .await;

    let mut p = provider("p-chat", Protocol::OpenAI, upstream_url);
    p.openai_wire = OpenAiWire::Chat;
    store.insert_provider(&p).unwrap();
    store.upsert_binding(&bind("codex", "p-chat", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-codex-test", "codex")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/responses",
        Some("kw-ag-codex-test"),
        r#"{"model":"gpt-5.5","input":"hello","stream":true}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = String::from_utf8(response_body(response).await.to_vec()).unwrap();

    // The typed sequence, in order, and no chat.completion chunks leaking through.
    for expected in [
        "event: response.created",
        "event: response.output_item.added",
        "event: response.content_part.added",
        "event: response.output_text.delta",
        "event: response.output_text.done",
        "event: response.completed",
    ] {
        assert!(text.contains(expected), "missing {expected} in:\n{text}");
    }
    assert!(!text.contains("chat.completion.chunk"), "{text}");
    assert!(
        text.find("response.created").unwrap() < text.find("response.completed").unwrap(),
        "created comes first"
    );
    assert!(text.contains("\"text\":\"hello\""), "{text}");

    let totals = wait_for_usage(&state, "codex", 1).await;
    assert_eq!(totals.input_tokens, 11);
    assert_eq!(totals.output_tokens, 2);
}

/// A provider that serves both wires is sent the request as it arrived — the
/// behaviour every provider had before the column existed, and the reason its
/// default is `both` rather than a guess.
#[tokio::test]
async fn responses_pass_through_when_the_provider_serves_both() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let captured: CapturedBodies = Arc::new(Mutex::new(Vec::new()));
    let bodies = captured.clone();
    let app = Router::new()
        .route(
            "/v1/responses",
            post(
                move |AxumState(b): AxumState<CapturedBodies>, body: axum::body::Bytes| async move {
                    if let Ok(v) = serde_json::from_slice::<Value>(&body) {
                        b.lock().unwrap().push(v);
                    }
                    Json(json!({"id": "resp_1", "object": "response", "output": []}))
                        .into_response()
                },
            ),
        )
        .with_state(captured);
    let upstream_url = spawn(app).await;

    // `provider()` leaves the wire at its default, which is the case under study.
    store
        .insert_provider(&provider("p-both", Protocol::OpenAI, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("codex", "p-both", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-codex-test", "codex")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/responses",
        Some("kw-ag-codex-test"),
        r#"{"model":"gpt-5.5","input":"hello"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // Cloned out of the guard: the assertions below await, and a std guard does
    // not survive an await point.
    let sent: Vec<Value> = bodies.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    // Unconverted: a Responses body is not a `messages` array.
    assert_eq!(sent[0]["input"], "hello");
    assert!(sent[0].get("messages").is_none(), "{:?}", sent[0]);
}

/// The reverse cell is refused with a reason rather than approximated: a Chat
/// request against a Responses-only provider would have to invent an `input`.
#[tokio::test]
async fn chat_inbound_to_a_responses_only_provider_is_refused_without_a_call() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let (upstream_url, captured) = mock_openai(MockReply::Json(json!({}))).await;

    let mut p = provider("p-resp", Protocol::OpenAI, upstream_url);
    p.openai_wire = OpenAiWire::Responses;
    store.insert_provider(&p).unwrap();
    store.upsert_binding(&bind("claude", "p-resp", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/chat/completions",
        Some("kw-ag-claude-test"),
        r#"{"model":"gpt-5.5","messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Responses"),
        "{body}"
    );
    assert!(
        captured.lock().unwrap().is_empty(),
        "the vendor is never asked a question it cannot answer"
    );
}

/// A 404 from a provider declared as serving both wires leaves the fix in the
/// log: the request went out unconverted, and only the user knows what their
/// endpoint really serves.
#[tokio::test]
async fn a_404_on_responses_leaves_the_wire_declaration_in_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let captured: CapturedBodies = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/v1/responses",
            post(
                |AxumState(b): AxumState<CapturedBodies>, body: axum::body::Bytes| async move {
                    if let Ok(v) = serde_json::from_slice::<Value>(&body) {
                        b.lock().unwrap().push(v);
                    }
                    (
                        StatusCode::NOT_FOUND,
                        Json(json!({"error": {"message": "unknown endpoint"}})),
                    )
                        .into_response()
                },
            ),
        )
        .with_state(captured);
    let upstream_url = spawn(app).await;

    store
        .insert_provider(&provider("p-both", Protocol::OpenAI, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("codex", "p-both", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-codex-test", "codex")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/responses",
        Some("kw-ag-codex-test"),
        r#"{"model":"gpt-5.5","input":"hello"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let rows = wait_for_log(&state, 1).await;
    let note = rows[0]
        .request_notes
        .as_deref()
        .expect("the fix is written down");
    assert!(note.contains("--openai-wire chat"), "{note}");
}

/// A key's "last used" is fed by real traffic, and the two states a reader has to
/// tell apart — never used, and used — are told apart.
///
/// The field exists for one decision, which is whether a key can be revoked, and
/// a value that only ever came from a fixture would not answer it.
#[tokio::test]
async fn a_client_key_reports_when_it_last_carried_a_request() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let upstream_body = json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "m",
        "content": [{"type": "text", "text": "hello"}],
        "usage": {"input_tokens": 10, "output_tokens": 2}
    });
    let (upstream_url, _captured) = mock_anthropic(MockReply::Json(upstream_body)).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    let used = store
        .upsert_client_key("kw-ag-claude-used", "claude")
        .unwrap();
    let idle = store
        .upsert_client_key("kw-ag-claude-idle", "claude")
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let data = data_plane_router(state.clone());
    let admin = admin_plane_router(state.clone());

    // Before any traffic, both keys say "never".
    let keys = admin_get(&admin, &state, "/api/client-keys").await;
    for key in keys.as_array().unwrap() {
        assert!(key.get("last_used_at").is_none(), "{key}");
    }

    let response = post_json(
        &data,
        "/v1/messages",
        Some("kw-ag-claude-used"),
        r#"{"model":"m","stream":false,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let totals = wait_for_usage(&state, "claude", 1).await;
    assert_eq!(totals.requests, 1);

    let keys = admin_get(&admin, &state, "/api/client-keys").await;
    let by_id: std::collections::HashMap<&str, &Value> = keys
        .as_array()
        .unwrap()
        .iter()
        .map(|k| (k["id"].as_str().unwrap(), k))
        .collect();
    let stamped = by_id[used.as_str()]["last_used_at"]
        .as_str()
        .expect("the key that carried the request is dated");
    // The row's `ts` is the write time of that request, so it is recent — and
    // compared as a string, which is how every `ts` filter in the store works.
    assert!(
        stamped.starts_with(&now_rfc3339()[..10]),
        "expected today, got {stamped}"
    );
    assert!(
        by_id[idle.as_str()].get("last_used_at").is_none(),
        "a key that has carried nothing is not dated"
    );
}

/// `GET /api/…` with the token the gateway minted, as a JSON value.
async fn admin_get(admin: &Router, state: &GatewayState, path: &str) -> Value {
    let token = state
        .store
        .app_setting(ADMIN_TOKEN_KEY)
        .expect("the gateway mints its admin token at startup");
    let response = admin
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(path)
                .header(ADMIN_TOKEN_HEADER, &token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    serde_json::from_slice(&response_body(response).await).unwrap()
}

/// A model allowlist written as a family serves every model in it — including
/// ones the vendor released after the list was written, which is the whole point
/// of a trailing `*`.
#[tokio::test]
async fn a_model_family_allowlist_serves_the_family_and_refuses_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let upstream = json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "m",
        "content": [{"type": "text", "text": "hello"}],
        "usage": {"input_tokens": 10, "output_tokens": 2}
    });
    let (upstream_url, captured) = mock_anthropic(MockReply::Json(upstream)).await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, upstream_url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    let scoped = store
        .upsert_client_key("kw-ag-claude-scoped", "claude")
        .unwrap();
    store
        .set_client_key_allowlists(&scoped, Some(r#"["claude-haiku-*"]"#), None)
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    state.reload_routes().unwrap();
    let app = data_plane_router(state.clone());

    // The family, including a model id that did not exist when the list was
    // written: the request is served.
    for model in ["claude-haiku-4-5", "claude-haiku-9-9-99999999"] {
        let response = post_json(
            &app,
            "/v1/messages",
            Some("kw-ag-claude-scoped"),
            &format!(r#"{{"model":"{model}","stream":false,"messages":[]}}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "{model}");
        let _ = response_body(response).await;
    }

    // Another family: refused, and the message shows the rule that refused it.
    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-scoped"),
        r#"{"model":"claude-opus-5","stream":false,"messages":[]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body: Value = serde_json::from_slice(&response_body(response).await).unwrap();
    assert_eq!(body["error"]["type"], "model_not_allowed");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("claude-haiku-*"),
        "the reader can see which rule refused them: {body}"
    );
    assert_eq!(
        captured.lock().unwrap().len(),
        2,
        "only the family was asked for"
    );
}

/// One session by id, and `null` — not 404 — for an id neither ledger has.
///
/// The `null` is load-bearing: the client has one read path, and it turns a
/// non-2xx into an error string. A 404 would leave the UI comparing messages to
/// tell "this session is gone" from "the gateway is unreachable".
#[tokio::test]
async fn a_session_reads_by_id_and_an_unknown_one_is_null() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    store
        .insert_provider(&provider(
            "p-ant",
            Protocol::Anthropic,
            "http://127.0.0.1:1".into(),
        ))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_imported_sessions(&[kiwanod::store::ImportedSession {
            import_key: "claude:s-1".into(),
            agent: "claude".into(),
            project: Some("acme".into()),
            title: Some("port the parser".into()),
            session_id: "s-1".into(),
            started_at: "2026-09-09T10:00:00+00:00".into(),
            ended_at: "2026-09-09T12:00:00+00:00".into(),
            turns: 4,
            input_tokens: 10,
            output_tokens: 2,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            tool_calls: Some(r#"[{"name":"Bash","count":9}]"#.into()),
            tool_uses: None,
            skills: None,
            imported_from: Some("buildbox".into()),
        }])
        .unwrap();

    let state = Arc::new(GatewayState::new(store).unwrap());
    let admin = admin_plane_router(state.clone());

    let one = admin_get(&admin, &state, "/api/sessions/s-1").await;
    assert_eq!(one["session_id"], "s-1");
    assert_eq!(one["title"], "port the parser");
    assert_eq!(one["machine"], "buildbox");
    assert_eq!(one["tool_calls"][0]["name"], "Bash");
    assert_eq!(one["source"], "imported");
    assert_eq!(one["requests"], 0, "no traffic for it");

    // An id nobody knows answers with a null body and 200 — see the doc comment.
    let missing = admin_get(&admin, &state, "/api/sessions/nobody-knows-this").await;
    assert!(missing.is_null(), "{missing}");
}

/// `GET /api/sessions?since=…` bounds from the instant the caller computed, and
/// `since` wins over `days` when both arrive.
///
/// The reason the parameter exists: the dashboard's window is whole *local
/// calendar days*, while `days=N` is a rolling span off the clock — an app
/// showing both has to send its own bound, or the two panels disagree at the day
/// boundary. Nothing else in the store is asked for a window this way.
#[tokio::test]
async fn the_session_list_takes_a_caller_computed_bound() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    store
        .insert_provider(&provider(
            "p-ant",
            Protocol::Anthropic,
            "http://127.0.0.1:1".into(),
        ))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();

    // Three sessions: one long ago, one yesterday, one inside today's bound.
    for (id, ts) in [
        ("s-old", "2026-01-01T10:00:00+00:00"),
        ("s-yesterday", "2026-09-08T10:00:00+00:00"),
        ("s-today", "2026-09-09T10:00:00+00:00"),
    ] {
        store
            .record_usage(&kiwanod::store::UsageRecord {
                ts: ts.into(),
                agent: "claude".into(),
                provider_id: Some("p-ant".into()),
                client_key_id: None,
                model: Some("m".into()),
                input_tokens: 1,
                output_tokens: 1,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                latency_ms: Some(10),
                status: "ok".into(),
                cost: None,
                cost_currency: None,
                cost_off_peak: None,
                project: None,
                session_id: Some(id.into()),
                import_key: None,
                imported_from: None,
                upstream_key: None,
            })
            .unwrap();
        store
            .insert_request_log(&kiwanod::store::RequestLogNew {
                ts: ts.into(),
                method: "POST".into(),
                path: "/v1/messages".into(),
                query: None,
                agent: Some("claude".into()),
                attribution: Some("key".into()),
                provider_id: Some("p-ant".into()),
                model: Some("m".into()),
                status_code: 200,
                error_kind: None,
                error_message: None,
                session_id: Some(id.into()),
                is_streaming: false,
                input_tokens: 1,
                output_tokens: 1,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                reasoning_tokens: 0,
                usage_missing: false,
                latency_ms: Some(10),
                first_token_ms: None,
                request_headers: None,
                response_headers: None,
                request_body: None,
                response_body: None,
                request_size: 0,
                response_size: 0,
                truncated: false,
                cost: None,
                cost_currency: None,
                cost_off_peak: None,
                request_notes: None,
                upstream_key: None,
                turns: None,
            })
            .unwrap();
    }

    let state = Arc::new(GatewayState::new(store).unwrap());
    let admin = admin_plane_router(state.clone());

    // A page of the list *plus* the size of the whole thing: the shape a pager
    // needs, and what keeps a response from growing with a machine's history.
    let all = admin_get(&admin, &state, "/api/sessions").await;
    assert_eq!(
        all["rows"].as_array().unwrap().len(),
        3,
        "no bound is every session"
    );
    assert_eq!(all["total"], 3);

    // One row a page, so the pager's arithmetic is pinned where it is computed
    // rather than only in the client that draws it.
    let first = admin_get(&admin, &state, "/api/sessions?page=1&page_size=1").await;
    assert_eq!(first["rows"].as_array().unwrap().len(), 1);
    assert_eq!(first["total"], 3, "the total is the list, not the page");
    let second = admin_get(&admin, &state, "/api/sessions?page=2&page_size=1").await;
    assert_ne!(
        first["rows"][0]["session_id"], second["rows"][0]["session_id"],
        "page two is a different session"
    );
    let past_the_end = admin_get(&admin, &state, "/api/sessions?page=99&page_size=1").await;
    assert!(past_the_end["rows"].as_array().unwrap().is_empty());
    assert_eq!(
        past_the_end["total"], 3,
        "and the total still says what exists"
    );

    let since = admin_get(
        &admin,
        &state,
        "/api/sessions?since=2026-09-09T00:00:00%2B00:00",
    )
    .await;
    let ids: Vec<&str> = since["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["s-today"], "the caller's instant is the bound");

    // Both spellings at once: the computed instant is the one that counts, and
    // `days` is what a caller that has not computed one gets.
    let both = admin_get(
        &admin,
        &state,
        "/api/sessions?days=365&since=2026-09-09T00:00:00%2B00:00",
    )
    .await;
    assert_eq!(
        both["rows"].as_array().unwrap().len(),
        1,
        "`since` wins over the rolling span"
    );
}

/// A streamed request keeps the notes a buffered one does.
///
/// The compat shim's rewrites happen before the upstream call and the
/// detector's finding is taken on the way in, so both exist regardless of how
/// the answer comes back. A streamed row that lost them would leave the one
/// place a credential finding is recorded — the note — empty for precisely the
/// traffic a coding agent produces all day.
#[tokio::test]
async fn a_streamed_request_keeps_its_request_notes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let (url, _captured) = mock_anthropic(MockReply::Sse(vec![
        "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":171}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    ]))
    .await;
    store
        .insert_provider(&provider("p-ant", Protocol::Anthropic, url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-ant", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","stream":true,"thinking":{"type":"disabled"},"messages":[
            {"role":"user","content":"go"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"hmm","signature":"sig"},
                {"type":"text","text":"done"}]},
            {"role":"user","content":"here: ghp_abcdefghijklmnopqrstuvwxyz"}
        ]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    // Drain the stream, which is what ends the request and persists the row.
    let _ = axum::body::to_bytes(response.into_body(), 1 << 20).await;

    let rows = wait_for_log(&state, 1).await;
    let notes = rows[0].request_notes.as_deref().unwrap_or_default();
    assert!(rows[0].is_streaming, "the row must be the streamed one");
    assert!(notes.contains("dlp: github-token"), "{notes:?}");
    assert!(
        notes.contains("assistant history: removed 1 thinking/redacted_thinking block(s)"),
        "{notes:?}"
    );
}

/// The shape this machine actually runs: an OpenAI-primary provider with a
/// registered Anthropic endpoint, and Claude Code streaming at `/v1/messages`.
/// The request never touches the OpenAI side at all, so its notes must be the
/// same ones a native Anthropic provider would produce.
#[tokio::test]
async fn a_streamed_request_on_an_alternate_endpoint_keeps_its_notes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let (url, _captured) = mock_anthropic(MockReply::Sse(vec![
        "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    ]))
    .await;
    let mut p = provider("p-dual", Protocol::OpenAI, "http://127.0.0.1:1".to_string());
    p.endpoints = vec![kiwanod::store::ProviderEndpoint {
        protocol: Protocol::Anthropic,
        base_url: url,
        api_path: None,
    }];
    store.insert_provider(&p).unwrap();
    store.upsert_binding(&bind("claude", "p-dual", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","stream":true,"thinking":{"type":"disabled"},"messages":[
            {"role":"user","content":"go"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"hmm","signature":"sig"},
                {"type":"text","text":"done"}]},
            {"role":"user","content":"here: ghp_abcdefghijklmnopqrstuvwxyz"}
        ]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = axum::body::to_bytes(response.into_body(), 1 << 20).await;

    let rows = wait_for_log(&state, 1).await;
    let notes = rows[0].request_notes.as_deref().unwrap_or_default();
    assert!(rows[0].is_streaming, "the row must be the streamed one");
    assert!(notes.contains("dlp: github-token"), "{notes:?}");
    assert!(
        notes.contains("assistant history: removed 1 thinking/redacted_thinking block(s)"),
        "{notes:?}"
    );
}

/// A converted request keeps the notes too.
///
/// The conversion paths (`convert.rs`, `convert_chat.rs`, …) are entered from
/// `forward` before the shim composition runs, and they hand the log straight
/// to the stream or the buffered response. So a request that is converted
/// carried no `dlp:` line and no shim line at all — on a machine whose only
/// provider is OpenAI-primary with an Anthropic endpoint, that is every
/// `/v1/messages` request, including the streamed ones an agent sends all day.
#[tokio::test]
async fn a_converted_request_keeps_its_request_notes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    // OpenAI chat upstream — reached through the Anthropic → OpenAI conversion.
    let (url, _captured) = mock_openai(MockReply::Json(json!({
        "id": "chatcmpl_1",
        "choices": [{"message": {"role": "assistant", "content": "ok"}}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1}
    })))
    .await;
    store
        .insert_provider(&provider("p-oai", Protocol::OpenAI, url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-oai", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","messages":[
            {"role":"user","content":"here: ghp_abcdefghijklmnopqrstuvwxyz"}
        ]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let rows = wait_for_log(&state, 1).await;
    let notes = rows[0].request_notes.as_deref().expect("a note");
    assert!(notes.contains("dlp: github-token"), "{notes:?}");
}

/// Conversion, streaming and the shim at once: the case this machine runs.
///
/// `/v1/messages` on an OpenAI-primary provider is converted; Claude Code
/// streams; and the shim's thinking-history rule fires on every turn of a long
/// conversation. All three have to leave their mark on the one note field.
#[tokio::test]
async fn a_streamed_converted_request_keeps_every_note() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    let (url, _captured) = mock_openai(MockReply::Sse(vec![
        "data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\n",
        "data: [DONE]\n\n",
    ]))
    .await;
    store
        .insert_provider(&provider("p-oai", Protocol::OpenAI, url))
        .unwrap();
    store.upsert_binding(&bind("claude", "p-oai", 0)).unwrap();
    store
        .upsert_client_key("kw-ag-claude-test", "claude")
        .unwrap();
    let state = Arc::new(GatewayState::new(store).unwrap());
    let app = data_plane_router(state.clone());

    let response = post_json(
        &app,
        "/v1/messages",
        Some("kw-ag-claude-test"),
        r#"{"model":"claude-sonnet-4-5","stream":true,"messages":[
            {"role":"user","content":"go"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"hmm","signature":"sig"},
                {"type":"text","text":"done"}]},
            {"role":"user","content":"here: ghp_abcdefghijklmnopqrstuvwxyz"}
        ]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = axum::body::to_bytes(response.into_body(), 1 << 20).await;

    let rows = wait_for_log(&state, 1).await;
    let notes = rows[0].request_notes.as_deref().expect("a note");
    assert!(notes.contains("dlp: github-token"), "{notes:?}");
    // The shim itself does not run on the conversion path (the converter owns
    // the body there), but the finding — the half that says something left the
    // machine — must always be present.
    assert!(notes.starts_with("dlp: github-token"), "{notes:?}");
}
