//! Data plane (:8317): agent clients → upstream providers (tech.md §4.1).
//!
//! Per request: classify path → protocol, attribute the placeholder key to an
//! agent (401 if it is missing or unknown — that key is the whole of this
//! plane's inbound auth, see `crate::router::route_agent`), select the bound
//! provider (strategy engine), then forward transparently. The forward leg
//! lives in [`crate::forward`].

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use std::sync::Arc;

use crate::log_capture::{persist_failure, RequestCapture};
use crate::protocol::{classify_path, PathProtocol};
use crate::router::resolve_via_engine;
use crate::server::{error_into_response, error_response, GatewayState};
use crate::store::DlpMode;

/// Data-plane router: the paths agents actually call, plus the two read-only
/// endpoints a probe or a scraper needs (see [`crate::metrics`] for why those
/// two are the exception to this plane's key gate).
pub fn data_plane_router(state: Arc<GatewayState>) -> Router {
    Router::new()
        .route("/v1/messages", post(proxy))
        .route("/v1/messages/count_tokens", post(proxy))
        .route("/v1/complete", post(proxy))
        .route("/v1/chat/completions", post(proxy))
        .route("/v1/responses", post(proxy))
        .route("/v1/completions", post(proxy))
        .route("/v1/embeddings", post(proxy))
        .route("/v1/models", get(proxy))
        // Gemini API (Gemini CLI): the model list plus the `{model}:{method}`
        // actions (generateContent / streamGenerateContent / countTokens), all
        // one path segment so a single param route covers them.
        .route("/v1beta/models", get(proxy))
        .route("/v1beta/models/{model_method}", post(proxy))
        .route("/health", get(health_probe))
        .route("/metrics", get(metrics))
        .fallback(not_found)
        .with_state(state)
}

async fn proxy(State(state): State<Arc<GatewayState>>, req: Request) -> Response {
    handle(state, req).await
}

/// Liveness for a supervisor: no key, no log row, no usage row.
async fn health_probe(State(state): State<Arc<GatewayState>>) -> Response {
    crate::metrics::health(&state)
}

/// Prometheus scrape: likewise outside the key gate and outside the meter.
///
/// When `KIWANO_METRICS_TOKEN` is configured, the `Authorization: Bearer`
/// bearer decides between the full exposition and a 401. When none is
/// configured the endpoint stays open — a scraper cannot be expected to hold
/// a token before one exists — but the per-agent labels come back redacted, so
/// the labels still aggregate without naming ids (see `crate::metrics`).
async fn metrics(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    let authorized = match state.metrics_token.as_deref() {
        None => true,
        Some(expected) => token_bearer(&headers).is_some_and(|t| constant_time_eq(t, expected)),
    };
    if !authorized {
        return error_response(
            None,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "kiwanod: /metrics requires the `Authorization: Bearer` metrics token",
        );
    }
    (
        [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
        crate::metrics::prometheus(&state, state.metrics_token.is_none()).await,
    )
        .into_response()
}

/// The `Authorization: Bearer <token>` value, when present and well-formed.
fn token_bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
}

/// Token compare that does not exit on the first differing byte: token
/// comparison is the one place a timing signal is worth the few cycles it costs.
fn constant_time_eq(a: &str, b: &str) -> bool {
    let mut diff = a.len() ^ b.len();
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

/// Axum-level fallback: paths no route matches never reach `handle`, so this
/// records the request-log row itself (every data-plane request is audited).
async fn not_found(State(state): State<Arc<GatewayState>>, req: Request) -> Response {
    let (parts, _body) = req.into_parts();
    let path = parts.uri.path().to_string();
    let query = parts.uri.query().map(|q| q.to_string());
    let capture = RequestCapture::start(
        state.log_config().enabled,
        parts.method.as_str(),
        &path,
        query.as_deref(),
        &parts.headers,
    );
    persist_failure(
        &state.store,
        capture.as_ref(),
        None,
        None,
        None,
        StatusCode::NOT_FOUND,
        "unsupported_path",
        "kiwanod: unknown data-plane path".to_string(),
    );
    error_response(
        None,
        StatusCode::NOT_FOUND,
        "unsupported_path",
        "kiwanod: unknown data-plane path",
    )
}

/// Shared request pipeline for POST and GET endpoints.
async fn handle(state: Arc<GatewayState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let method = parts.method.clone();
    let path = parts.uri.path().to_string();
    let inbound_headers = parts.headers.clone();
    let query = parts.uri.query().map(|q| q.to_string());

    // Request-log capture starts here so even rejected requests are recorded.
    let log_cfg = state.log_config();
    let mut capture = RequestCapture::start(
        log_cfg.enabled,
        method.as_str(),
        &path,
        query.as_deref(),
        &inbound_headers,
    );

    let key = crate::server::extract_placeholder_key(&parts.headers);
    let inbound = match classify_path(&path) {
        PathProtocol::Fixed(p) => Some(p),
        PathProtocol::Ambiguous => None, // resolved via agent attribution
        PathProtocol::Unknown => {
            persist_failure(
                &state.store,
                capture.as_ref(),
                None,
                None,
                None,
                StatusCode::NOT_FOUND,
                "unsupported_path",
                format!("kiwanod: no protocol mapping for path `{path}`"),
            );
            return error_response(
                None,
                StatusCode::NOT_FOUND,
                "unsupported_path",
                &format!("kiwanod: no protocol mapping for path `{path}`"),
            );
        }
    };

    // Who is calling, before any byte of the body is read. The data plane
    // buffers the body to meter and replay it, and nothing limits how many
    // requests may be in flight, so an unknown key is refused at the door
    // rather than after its upload. What the key is *allowed* (its model list,
    // its providers, its budget) still needs the body and is checked later, in
    // [`resolve_via_engine`].
    if let Err(e) = crate::router::authenticate_via_key(&state.route_table(), key.as_deref()) {
        let message = e.to_string();
        persist_failure_for_headers(
            &state,
            capture.as_ref(),
            &inbound_headers,
            None,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            message,
        );
        return error_response(
            inbound,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            &e.to_string(),
        );
    }

    // A body the gateway cannot decode is refused here, before any bytes are
    // read: everything downstream reads the JSON the client meant to send, and
    // a compressed body reaches all of it as binary that quietly parses to
    // nothing. See [`unsupported_content_encoding`].
    if let Some(coding) = unsupported_content_encoding(&inbound_headers) {
        persist_failure_for_headers(
            &state,
            capture.as_ref(),
            &inbound_headers,
            key.as_deref(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_content_encoding",
            format!(
                "kiwanod: request body is content-encoded as `{coding}`; send it uncompressed \
                 (the gateway reads the body to meter and convert it)"
            ),
        );
        return error_response(
            inbound,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_content_encoding",
            &format!(
                "kiwanod: request body is content-encoded as `{coding}`; send it uncompressed"
            ),
        );
    }

    // Read the full body (needed for usage capture and replay upstream). The
    // cap is the operator's (see `store::BodyLimitConfig`), read once per
    // request so a `/reload` lands on the next one.
    let max_body_bytes = state.max_body_bytes();
    let body_bytes = match axum::body::to_bytes(body, max_body_bytes).await {
        Ok(b) => b,
        Err(e) => {
            // Two different failures arrive here as one error: the body crossed
            // the cap, or the transfer itself broke. Only the first is a 413 —
            // a client whose connection died gets 400, because telling it its
            // request was too large is a lie it would act on by trimming a body
            // that was never the problem.
            let over_cap = over_the_cap(&e);
            let status = if over_cap {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            let kind = if over_cap {
                "body_too_large"
            } else {
                "body_read_failed"
            };
            // The number an operator has to change is in the message. It used
            // to read "length limit exceeded", which names no ceiling and no
            // setting: the reader could see the wall but not its height.
            let message = if over_cap {
                format!(
                    "kiwanod: request body is over this gateway's {} admission limit \
                     (raise it with `kiwano settings set --key max_body_bytes=<bytes>`)",
                    human_bytes(max_body_bytes)
                )
            } else {
                format!("kiwanod: failed to read request body: {e}")
            };
            // A 413 is refused before the body exists, so everything a
            // successful request would have filled in from it — the size, the
            // session, the turn count — has to come from somewhere else. See
            // [`persist_failure_for_headers`], which fills the row; the wall's
            // height and the read error ride the log line, because those are
            // the two things a reader diagnoses from.
            let declared = declared_content_length(&inbound_headers);
            let session = session_hint_from_headers(&inbound_headers);
            tracing::warn!(
                method = %method,
                path = %path,
                status = status.as_u16(),
                kind = %kind,
                limit_bytes = max_body_bytes,
                declared_bytes = ?declared,
                session = ?session,
                error = %e,
                "request refused: the body could not be read"
            );
            persist_failure_for_headers(
                &state,
                capture.as_ref(),
                &inbound_headers,
                key.as_deref(),
                status,
                kind,
                message.clone(),
            );
            return error_response(inbound, status, kind, &message);
        }
    };
    if let Some(c) = capture.as_mut() {
        c.set_body(&body_bytes, log_cfg.max_body_bytes, &state.redactor());
    }

    // The credential detector's read of the same bytes. It reports and never
    // blocks, so it sits here rather than in front of the forward: nothing
    // downstream waits on it, and a rule that fired cannot fail a request.
    //
    // Two facts about *what* it sees, both worth knowing rather than
    // discovering. The scan runs on the client's own bytes, before the compat
    // shim rewrites them — the shim only removes, so this is the conservative
    // direction: it can report something the shim was about to strip, never
    // miss something the shim adds. And its reach follows `max_body_bytes`, the
    // same cap the capture uses, so a finding past the cap is a body the log
    // would not have kept either.
    //
    // With the request-log switch off there is no capture to write a note to,
    // so the detector is silent — the mode governs a pass whose only output is
    // a log line.
    if let Some(c) = capture.as_mut() {
        if state.dlp_mode() == DlpMode::Alert {
            c.dlp_note = crate::dlp::render(&crate::dlp::scan(&body_bytes, log_cfg.max_body_bytes));
        }
    }

    // Attribution + strategy-engine provider selection (tech.md §4.7).
    let table = state.route_table();
    let session = session_hint(&parts.headers, &body_bytes);
    if let Some(c) = capture.as_mut() {
        c.session_id = session.clone();
    }
    // The model the client asked for, read before resolution because a client
    // key may allow-list models and an allowlist has to be consulted before the
    // upstream call. The forward leg parses the model again for metering, and it
    // is the same function on the same bytes, so the two cannot disagree.
    let model =
        crate::meter::request_model(&body_bytes).or_else(|| crate::meter::model_from_path(&path));
    // The inbound protocol is passed to `forward` below, not to attribution:
    // it decides which upstream endpoint is spoken to, never which agent pays.
    let plan = match resolve_via_engine(
        &table,
        &state.engine,
        &state.store,
        &state.limits(),
        key.as_deref(),
        session.as_deref(),
        model.as_deref(),
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            let message = e.to_string();
            let (agent, kind) = match &e {
                crate::error::GatewayError::Unauthorized(_) => (None, "unauthorized"),
                crate::error::GatewayError::NoBinding(a) => (Some(a.clone()), "no_provider_bound"),
                crate::error::GatewayError::AllOverLimit { agent, .. } => {
                    (Some(agent.clone()), "provider_over_limit")
                }
                // Attributed to the agent, because that is who this refusal is
                // about: the store holds no provider for it.
                crate::error::GatewayError::AgentOverLimit { agent, .. } => {
                    (Some(agent.clone()), "agent_over_limit")
                }
                // The three credential refusals are attributed the same way, and
                // each keeps its own kind so the log says which list or which
                // ceiling refused — the same string the client was told.
                crate::error::GatewayError::ClientOverLimit { agent, .. } => {
                    (Some(agent.clone()), "client_over_limit")
                }
                crate::error::GatewayError::ModelNotAllowed { agent, .. }
                | crate::error::GatewayError::ModelUnverifiable { agent } => {
                    (Some(agent.clone()), "model_not_allowed")
                }
                crate::error::GatewayError::ProviderNotAllowed { agent, .. } => {
                    (Some(agent.clone()), "provider_not_allowed")
                }
                _ => (None, "routing_error"),
            };
            let resp = error_into_response(e, inbound);
            persist_failure(
                &state.store,
                capture.as_ref(),
                agent,
                None,
                None,
                resp.status(),
                kind,
                message,
            );
            return resp;
        }
    };

    // Replay the request down the plan until somebody serves it or the plan runs
    // out. This is the request's own failover: the plan is ordered best-first,
    // and a candidate that answers 408/429/5xx has simply not served this
    // request — the client asked once and is owed one answer, not a list of the
    // gateway's misfortunes.
    //
    // The plan as a whole carries the same budget a single candidate's retry
    // loop does (`forward/upstream.rs`): a candidate whose Layer-A retries fit
    // inside the budget can still stack N candidates past what any client would
    // wait for, so the replay stops handing the request onward once the clock
    // says the client is gone — the last answer is what the caller gets.
    //
    // Attempts are logged as they happen, so a failed-over request leaves the
    // failed candidate's row beside the one that served it: that pair is how
    // someone learns their primary is flaking. Usage is untouched by the failed
    // attempt — nothing was metered, so nothing was billed.
    let plan_started = std::time::Instant::now();
    for tried in 0..plan.candidates.len() {
        let last = tried + 1 == plan.candidates.len();
        let attempt = plan.attempt(tried).expect("tried is within the plan");
        let provider_id = attempt.provider.id.clone();

        tracing::info!(
            method = %method,
            path = %path,
            agent = %plan.agent,
            attribution = ?plan.attribution,
            provider = %provider_id,
            attempt = tried + 1,
            body_bytes = body_bytes.len(),
            "routing request"
        );

        // MVP transparent forward requires the provider to speak the inbound
        // protocol (conversion is adapters territory, wired in later phases).
        // Ambiguous paths (GET /v1/models) forward natively to the provider.
        // Query strings are forwarded untouched by the forward leg.
        // The in-flight seat is held for the whole attempt (retries included —
        // they are this candidate's work, not new candidates'), and released
        // when the guard drops: the gauge least-busy reads stays honest about
        // how busy each candidate actually is.
        let _inflight = state.engine.inflight_guard(&plan.agent, &provider_id).await;
        let response = crate::forward::forward(
            state.clone(),
            method.clone(),
            path.clone(),
            query.clone(),
            inbound_headers.clone(),
            body_bytes.clone(),
            attempt,
            inbound,
            capture.clone(),
        )
        .await;

        if last
            || !crate::forward::is_retryable_status(response.status())
            || plan_started.elapsed() + std::time::Duration::from_secs(1)
                >= crate::forward::RETRY_BUDGET
        {
            if !last {
                tracing::warn!(
                    provider = %provider_id,
                    status = %response.status(),
                    attempt = tried + 1,
                    "retry budget exhausted for the whole plan; handing the answer on"
                );
            }
            return response;
        }
        tracing::warn!(
            provider = %provider_id,
            status = %response.status(),
            attempt = tried + 1,
            "provider did not serve the request; failing over to the next candidate"
        );
    }
    unreachable!("the loop returns on its last iteration")
}

/// The request headers through which an agent states its session id. An agent
/// that sends none of these and none of the body markers below gets the
/// derived fallback ([`derived_session_hint`]) rather than no session.
///
/// - `x-claude-code-session-id` — Claude Code 2.1.276 and newer. Read ahead
///   of its `metadata.user_id`, which is a JSON blob around the id rather
///   than the id itself.
/// - `x-grok-session-id` — grok-build, unconditionally on every request.
/// - `x-session-id` — OpenCode, on every request to every provider.
/// - `session_id`, `x-session-affinity` — OpenClaw, when its model declares
///   `sendSessionAffinityHeaders` (the takeover writes that declaration);
///   OpenCode sends `x-session-affinity` too.
/// - `session-id` — Codex, agreeing with the body markers below.
const SESSION_HEADERS: [&str; 6] = [
    "x-claude-code-session-id",
    "x-grok-session-id",
    "x-session-id",
    "x-session-affinity",
    "session_id",
    "session-id",
];

/// Roundrobin session identity (tech.md §4.7: session-granularity rotation to
/// preserve the upstream prompt cache): the explicit `x-kw-session` header
/// wins, then the agents' own session headers ([`SESSION_HEADERS`]), then the
/// Anthropic body's `metadata.user_id`, then the Responses body's
/// `client_metadata.session_id` (which is what Codex sends), then
/// `prompt_cache_key`, then body top-level `session_id`, and finally — for a
/// client that states nothing at all — the derived opening fingerprint
/// ([`derived_session_hint`]).
///
/// The headers tier exists because three agents state their session nowhere
/// else: grok-build and OpenCode only put it in headers, and OpenClaw only
/// when the takeover has declared the model (see
/// `upsert_openclaw_models_json`). They outrank the body tier for Claude Code
/// because its body marker is a JSON blob with the id inside it; for every
/// other agent the two tiers either agree or only one is present.
///
/// The last two body markers are not called "session" by the client that
/// sends them, and they are read anyway: a `prompt_cache_key` is the client
/// stating which requests share a cache prefix, which is the whole reason to
/// keep a session on one candidate. Codex sends both and they agree; a client
/// whose `prompt_cache_key` changes per request gets a fresh session each
/// time, which is the behaviour it would have had without any hint at all —
/// so reading it cannot make a client worse off than it is today, only
/// better.
pub fn session_hint(headers: &axum::http::HeaderMap, body: &[u8]) -> Option<String> {
    if let Some(id) = session_hint_from_headers(headers) {
        return Some(id);
    }
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let body_ids = [
        v.pointer("/metadata/user_id"),
        v.pointer("/client_metadata/session_id"),
        v.get("prompt_cache_key"),
        v.get("session_id"),
    ]
    .into_iter()
    .flatten()
    .filter_map(|x| x.as_str());
    for raw in body_ids {
        if let Some(id) = stated_session_id(raw) {
            return Some(id);
        }
    }
    derived_session_hint(&v)
}

/// The header tier of [`session_hint`], on its own.
///
/// Split out for the one caller that has headers but no body: a request refused
/// before its body was read (413) still names the conversation it belongs to
/// when the client states it in a header, and a row with a session is worth
/// more than one without. Body-derived ids are not available there by
/// construction — and a body-derived *fingerprint* is not invented either,
/// because a hash of a request we never read is not evidence of anything.
fn session_hint_from_headers(headers: &axum::http::HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("x-kw-session").and_then(|v| v.to_str().ok()) {
        if let Some(id) = stated_session_id(v) {
            return Some(id);
        }
    }
    for name in SESSION_HEADERS {
        if let Some(v) = headers.get(name).and_then(|v| v.to_str().ok()) {
            if let Some(id) = stated_session_id(v) {
                return Some(id);
            }
        }
    }
    None
}

/// The request body's content coding, or `None` when it is identity.
///
/// The gateway reads the body to meter it, convert it and replay it — all of
/// which are written against the JSON the client meant to send. A body that
/// arrives compressed is decoded by nothing here, so it is refused rather than
/// passed on: forwarding the raw bytes (with the header) means the upstream sees
/// a 400 it cannot explain, and reading them as a body means the session hint,
/// the model, the compat shim and the credential scan all see binary and quietly
/// give up — a request that is metered as nothing and allowed to skip a model
/// allowlist. Either way the client is told a ceiling it does not have.
///
/// 415 rather than decompression: the point of compressing a 33 MB body is that
/// the *upstream* should not have to take it at that size, and decompressing it
/// here would spend the memory and CPU on this machine to rebuild the thing the
/// client avoided sending — and it would then be captured, scanned and re-read
/// at full size.
fn unsupported_content_encoding(headers: &axum::http::HeaderMap) -> Option<String> {
    let raw = headers
        .get(axum::http::header::CONTENT_ENCODING)?
        .to_str()
        .ok()?
        .trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("identity") {
        return None;
    }
    Some(raw.to_string())
}

/// A pre-body refusal's row: the attribution a request states in its headers.
///
/// Shared by the two walls that stand in front of the body — a 413 and a 415 —
/// because what they can honestly say about a request is the same, and a row
/// that says it differently in each case is two rows to keep in step. The
/// declared length is the size the client meant to send, the header tier of the
/// session hint is the conversation it named, and the key names the agent when
/// this gateway minted it (the same reading `route_agent` takes: a key it did
/// not mint is nobody's request).
fn persist_failure_for_headers(
    state: &GatewayState,
    capture: Option<&RequestCapture>,
    headers: &HeaderMap,
    key: Option<&str>,
    status: StatusCode,
    kind: &str,
    message: String,
) {
    let agent = key.and_then(|k| state.route_table().agent_for_key(k).map(str::to_string));
    let session = session_hint_from_headers(headers);
    let mut owned = capture.cloned();
    if let Some(c) = owned.as_mut() {
        if let Some(bytes) = declared_content_length(headers) {
            c.set_declared_size(bytes);
        }
        c.session_id = session.clone();
    }
    tracing::warn!(
        method = %owned.as_ref().map(|c| c.method.as_str()).unwrap_or("-"),
        path = %owned.as_ref().map(|c| c.path.as_str()).unwrap_or("-"),
        status = status.as_u16(),
        kind = %kind,
        declared_bytes = ?owned.as_ref().map(|c| c.request_size).filter(|n| *n > 0),
        agent = ?agent,
        session = ?session,
        %message,
        "request refused: body not read"
    );
    persist_failure(
        &state.store,
        owned.as_ref(),
        agent.clone(),
        agent.as_ref().map(|_| "key".to_string()),
        None,
        status,
        kind,
        message,
    );
}

/// Whether `axum::body::to_bytes` failed because the body crossed the cap, as
/// opposed to the transfer breaking underneath it.
///
/// `to_bytes` funnels both into one `axum_core::Error`; the documented way to
/// tell them apart is the error's source, which is a `LengthLimitError` only for
/// the cap. Getting this wrong in the other direction matters: a client whose
/// connection dropped would be told its request was too large, and would go
/// trim a body that was never the problem.
fn over_the_cap(e: &axum::Error) -> bool {
    std::error::Error::source(e).is_some_and(|s| s.is::<http_body_util::LengthLimitError>())
}

/// A byte count in the unit a person reads it in: `32 MiB`, `1.5 MiB`, `96 KiB`.
///
/// The cap is configured in bytes and discussed in megabytes, and a message
/// that says `52428800` makes the reader do the arithmetic the message exists to
/// save them. Binary units (MiB, not MB) because that is what the setting is —
/// `32 * 1024 * 1024`, printed as "32 MiB" rather than a rounded 33.5 MB that
/// matches nothing in the config.
fn human_bytes(bytes: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = KIB * 1024;
    if bytes >= MIB {
        let mib = bytes as f64 / MIB as f64;
        // An exact multiple stays an integer: "32 MiB", not "32.0 MiB".
        if bytes.is_multiple_of(MIB) {
            format!("{} MiB", bytes / MIB)
        } else {
            format!("{mib:.1} MiB")
        }
    } else if bytes >= KIB {
        format!("{} KiB", (bytes as f64 / KIB as f64).round() as usize)
    } else {
        format!("{bytes} bytes")
    }
}

/// The size the client declared in `Content-Length`, when it declared one.
///
/// A refused request has no bytes to measure, and a zero in `request_size`
/// reads as "an empty request" — the opposite of what a 413 is about. The
/// declared length is the honest stand-in; a chunked request declares nothing
/// and leaves the column at zero, which is then a truthful "not stated".
pub(crate) fn declared_content_length(headers: &axum::http::HeaderMap) -> Option<i64> {
    headers
        .get(axum::http::header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|n| *n >= 0)
}

/// Normalize one session marker a client stated, wherever it stated it.
///
/// Returns `None` for values that state no session at all:
///
/// * **Placeholders** — CodeRex's `metadata.user_id` is
///   `{"device_id":"unknown","session_id":"unknown",…}` on requests that name
///   no session, and each such blob landed in the log as its own session id
///   (672 of them on one machine), one request per "conversation". A stated
///   "unknown" is the client saying there is nothing to group by, so the tier
///   falls through to the next marker and finally to the derived fingerprint —
///   the same answer a client that states nothing gets.
/// * **JSON blobs around the id** — Claude Code's `metadata.user_id` is a JSON
///   string carrying `session_id`, and so is CodeRex's. The blob's other keys
///   (`turn_id`, `request_id`, `device_id`) are per-request bookkeeping: used
///   verbatim as the identity they make every request a session of one, which
///   is the failure this normalization exists to prevent. Only a blob that
///   actually carries `session_id` is unwrapped; anything else is left as the
///   client stated it.
fn stated_session_id(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(blob) = serde_json::from_str::<serde_json::Value>(raw) {
        if let Some(inner) = blob.get("session_id").and_then(|s| s.as_str()) {
            return stated_session_id(inner);
        }
    }
    if matches!(
        raw.to_ascii_lowercase().as_str(),
        "unknown" | "none" | "null" | "undefined" | "n/a"
    ) {
        return None;
    }
    Some(raw.to_string())
}

/// The last tier of [`session_hint`], for a client that states no session
/// marker anywhere — Pi's chat-completions builder has no session field at
/// all, and it covers any future agent in the same position without a
/// per-agent rule: a fingerprint of the conversation's opening (the
/// top-level `system`, then the messages up to and including the first
/// `user` turn). Agents resend the full history on every request, so the
/// opening is stable for a conversation's whole life.
///
/// Two conversations only fingerprint alike when they open identically —
/// and requests sharing an opening share a prompt-cache prefix, so grouping
/// them is the behaviour the hint exists for, not a misread. A body whose
/// messages never reach a `user` turn yields nothing: the system prompt
/// alone is shared by every conversation in a project, which is a
/// fingerprint of the project, not of a session.
///
/// The `derived:` prefix keeps the guess visibly distinct from an id the
/// client stated — the log columns and the insights report can tell the two
/// apart instead of presenting a heuristic as a fact.
fn derived_session_hint(v: &serde_json::Value) -> Option<String> {
    use sha2::Digest;
    let messages = v.get("messages")?.as_array()?;
    let mut hasher = sha2::Sha256::new();
    if let Some(system) = v.get("system") {
        hasher.update(system.to_string().as_bytes());
    }
    let mut reached_user = false;
    for message in messages {
        hasher.update(message.to_string().as_bytes());
        if message.get("role").and_then(|r| r.as_str()) == Some("user") {
            reached_user = true;
            break;
        }
    }
    if !reached_user {
        return None;
    }
    let digest = hasher.finalize();
    let short: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    Some(format!("derived:{short}"))
}

/// Build the upstream URL for a provider and inbound path.
pub fn upstream_url(provider: &crate::router::UpstreamProvider, path: &str) -> String {
    compose_upstream(&provider.base_url, provider.api_path.as_deref(), path)
}

/// The same composition from its parts, for a caller that has a stored row
/// rather than a route-table candidate — the Apps screen's latency test, which
/// has to reach a provider that is bound to nobody.
///
/// One function so the two cannot compose the URL differently: a test that
/// measured a URL the gateway would never send to would report a latency for a
/// request nobody makes.
pub fn compose_upstream(base_url: &str, api_path: Option<&str>, path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let prefix = api_path
        .map(|p| p.trim_end_matches('/'))
        .filter(|p| !p.is_empty());
    match prefix {
        Some(p) if !p.starts_with('/') => format!("{base}/{p}{}", normalized(path)),
        Some(p) => format!("{base}{p}{}", normalized(path)),
        None => format!("{base}{}", normalized(path)),
    }
}

fn normalized(path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Protocol;

    fn prov(base: &str, api_path: Option<&str>) -> crate::router::UpstreamProvider {
        crate::router::UpstreamProvider {
            id: "p".into(),
            name: "p".into(),
            catalog_id: None,
            protocol: Protocol::Anthropic,
            openai_wire: Default::default(),
            base_url: base.into(),
            api_path: api_path.map(Into::into),
            endpoints: Vec::new(),
            endpoint_models: Vec::new(),
            api_key: None,
            extra_keys: Vec::new(),
            weight: 1,
            win_start: None,
            win_end: None,
            timeout_secs: None,
            retries: None,
            headers: None,
            proxy: None,
        }
    }

    #[test]
    fn session_hint_prefers_header_then_body() {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-kw-session", axum::http::HeaderValue::from_static("s-1"));
        assert_eq!(
            session_hint(&h, br#"{"metadata":{"user_id":"u-9"}}"#).as_deref(),
            Some("s-1")
        );

        let empty = axum::http::HeaderMap::new();
        assert_eq!(
            session_hint(
                &empty,
                br#"{"metadata":{"user_id":"user_acct__session_xyz"}}"#
            )
            .as_deref(),
            Some("user_acct__session_xyz")
        );
        assert_eq!(
            session_hint(&empty, br#"{"session_id":"abc"}"#).as_deref(),
            Some("abc")
        );
        assert_eq!(session_hint(&empty, b"not json"), None);
        assert_eq!(
            session_hint(&empty, br#"{"metadata":{"user_id":42}}"#),
            None
        );

        // Codex nests its conversation id in `client_metadata`, and sends the
        // same value as `prompt_cache_key` at the top level. Neither spelling
        // was read, so every Codex request was a session of one — the log
        // columns were null and roundrobin could not keep a conversation on
        // the candidate whose prompt cache it had warmed.
        assert_eq!(
            session_hint(
                &empty,
                br#"{"client_metadata":{"session_id":"01a0838a-6ce7","turn_id":"t1"},"prompt_cache_key":"01a0838a-6ce7"}"#
            )
            .as_deref(),
            Some("01a0838a-6ce7")
        );
        // …and the cache key alone is enough when that is all a client sends:
        // it is the client saying which requests share a prefix.
        assert_eq!(
            session_hint(&empty, br#"{"prompt_cache_key":"ck-7"}"#).as_deref(),
            Some("ck-7")
        );
        // A client that sends neither is exactly where it was before.
        assert_eq!(session_hint(&empty, br#"{"model":"gpt-5.1"}"#), None);
    }

    #[test]
    fn session_hint_unwraps_blob_user_id_and_ignores_unknown() {
        let empty = axum::http::HeaderMap::new();

        // CodeRex's `metadata.user_id` is a JSON blob carrying `session_id`
        // plus per-request bookkeeping (turn_id, request_id, device_id). The
        // id is the statement; used verbatim, the blob made every request a
        // session of one. The blob unwraps to the id it carries.
        assert_eq!(
            session_hint(
                &empty,
                br#"{"metadata":{"user_id":"{\"device_id\":\"unknown\",\"session_id\":\"e32baae9\",\"turn_id\":\"4\",\"request_id\":\"11ffc6bf\"}"}}"#
            )
            .as_deref(),
            Some("e32baae9")
        );

        // A blob whose session_id is the "unknown" placeholder states that
        // there is no session: the tier falls through to the next marker, and
        // with nothing else stated, to the derived fingerprint — not to a
        // per-request "session" keyed by the blob's bookkeeping.
        let with_messages = br#"{"metadata":{"user_id":"{\"device_id\":\"unknown\",\"session_id\":\"unknown\",\"turn_id\":\"4\",\"request_id\":\"11ffc6bf\"}"},"messages":[
            {"role":"system","content":"you are coderex"},
            {"role":"user","content":"hello"}
        ]}"#;
        let id = session_hint(&empty, with_messages).expect("a derived fallback");
        assert!(id.starts_with("derived:"), "{id}");

        // A body-level `session_id` that survives the placeholders wins over
        // the fingerprint, and placeholders among the body tiers fall through
        // to a real marker in a later tier.
        assert_eq!(
            session_hint(&empty, br#"{"session_id":"unknown"}"#).as_deref(),
            None
        );
        assert_eq!(
            session_hint(
                &empty,
                br#"{"metadata":{"user_id":"unknown"},"session_id":"body-9"}"#
            )
            .as_deref(),
            Some("body-9")
        );

        // The same normalization applies to the header tier: a stated
        // "unknown" header is not a session, and the body tier gets its turn.
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-session-id", "unknown".parse().unwrap());
        assert_eq!(
            session_hint(&h, br#"{"session_id":"body-2"}"#).as_deref(),
            Some("body-2")
        );
    }

    #[test]
    fn session_hint_reads_the_agents_own_headers() {
        let mut h = axum::http::HeaderMap::new();

        // grok-build states its session in a header and nowhere else.
        h.insert("x-grok-session-id", "gs-1".parse().unwrap());
        assert_eq!(
            session_hint(&h, br#"{"model":"grok-4"}"#).as_deref(),
            Some("gs-1")
        );

        // OpenCode sends two spellings of the same id; the first wins.
        h.clear();
        h.insert("x-session-id", "ses_abc123".parse().unwrap());
        h.insert("x-session-affinity", "ses_abc123".parse().unwrap());
        assert_eq!(
            session_hint(&h, br#"{"model":"gpt-5.1"}"#).as_deref(),
            Some("ses_abc123")
        );

        // OpenClaw's affinity set, including the underscore spelling.
        h.clear();
        h.insert("session_id", "oc-9".parse().unwrap());
        h.insert("x-client-request-id", "oc-9".parse().unwrap());
        h.insert("x-session-affinity", "oc-9".parse().unwrap());
        assert_eq!(session_hint(&h, b"").as_deref(), Some("oc-9"));

        // Codex's header agrees with its body markers; either is the same id.
        h.clear();
        h.insert("session-id", "01a0838a-6ce7".parse().unwrap());
        assert_eq!(
            session_hint(&h, br#"{"prompt_cache_key":"01a0838a-6ce7"}"#).as_deref(),
            Some("01a0838a-6ce7")
        );

        // Claude Code's header outranks its metadata.user_id, which is a JSON
        // blob around the id rather than the id itself.
        h.clear();
        h.insert("x-claude-code-session-id", "uuid-clean".parse().unwrap());
        assert_eq!(
            session_hint(
                &h,
                br#"{"metadata":{"user_id":"{\"session_id\":\"uuid-clean\"}"}}"#
            )
            .as_deref(),
            Some("uuid-clean")
        );

        // An explicit x-kw-session still outranks every agent header.
        h.insert("x-kw-session", "mine".parse().unwrap());
        assert_eq!(session_hint(&h, b"").as_deref(), Some("mine"));

        // An empty agent header falls through to the body tier.
        h.clear();
        h.insert("x-grok-session-id", "  ".parse().unwrap());
        assert_eq!(
            session_hint(&h, br#"{"session_id":"body-1"}"#).as_deref(),
            Some("body-1")
        );
    }

    #[test]
    fn session_hint_derives_a_fingerprint_from_the_conversation_opening() {
        let empty = axum::http::HeaderMap::new();

        // Pi's chat-completions shape: no header, no session field — the
        // opening (system + first user turn) is what identifies it.
        let turn1 = br#"{"model":"gpt-5.1","messages":[
            {"role":"system","content":"you are pi"},
            {"role":"user","content":"hello"}
        ]}"#;
        let id1 = session_hint(&empty, turn1).expect("a derived id");
        assert!(id1.starts_with("derived:"), "{id1}");

        // A later turn of the same conversation resends the same opening:
        // the fingerprint holds.
        let turn2 = br#"{"model":"gpt-5.1","messages":[
            {"role":"system","content":"you are pi"},
            {"role":"user","content":"hello"},
            {"role":"assistant","content":"hi there"},
            {"role":"user","content":"fix the tests"}
        ]}"#;
        assert_eq!(session_hint(&empty, turn2).as_deref(), Some(id1.as_str()));

        // A different opening is a different session.
        let other = br#"{"messages":[
            {"role":"system","content":"you are pi"},
            {"role":"user","content":"goodbye"}
        ]}"#;
        assert_ne!(session_hint(&empty, other).as_deref(), Some(id1.as_str()));

        // A client-stated marker still outranks the fingerprint.
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-session-id", "ses_real".parse().unwrap());
        assert_eq!(session_hint(&h, turn1).as_deref(), Some("ses_real"));

        // No user turn reached: the system prompt alone fingerprints the
        // project, not a session, so it yields nothing.
        let system_only = br#"{"messages":[{"role":"system","content":"you are pi"}]}"#;
        assert_eq!(session_hint(&empty, system_only), None);
    }

    #[test]
    fn upstream_url_composition() {
        assert_eq!(
            upstream_url(&prov("https://api.anthropic.com", None), "/v1/messages"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            upstream_url(
                &prov("https://api.deepseek.com/", Some("/anthropic")),
                "/v1/messages"
            ),
            "https://api.deepseek.com/anthropic/v1/messages"
        );
        assert_eq!(
            upstream_url(
                &prov("https://api.x.com", Some("anthropic")),
                "/v1/messages"
            ),
            "https://api.x.com/anthropic/v1/messages"
        );
    }

    // ── the 413 path ────────────────────────────────────────────────────

    #[test]
    fn the_header_tier_of_the_session_hint_stands_without_a_body() {
        // What a refused request has: headers only. The body tier is gone by
        // construction, and the header tier is what is left — a row with a
        // session is worth more than one without.
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-kw-session", "kw-1".parse().unwrap());
        assert_eq!(session_hint_from_headers(&h).as_deref(), Some("kw-1"));

        h.clear();
        h.insert("x-session-id", "ses_9".parse().unwrap());
        assert_eq!(session_hint_from_headers(&h).as_deref(), Some("ses_9"));

        // Nothing in the headers, and no body to look at: no session. A
        // fingerprint of a conversation the gateway never read would be an
        // invention, not a reading.
        let empty = axum::http::HeaderMap::new();
        assert_eq!(session_hint_from_headers(&empty), None);

        // A stated placeholder is still not a session, same as on the full
        // hint: the header tier shares `stated_session_id` rather than
        // re-deciding what a stated value means.
        h.clear();
        h.insert("x-session-id", "unknown".parse().unwrap());
        assert_eq!(session_hint_from_headers(&h), None);
    }

    #[test]
    fn the_declared_length_is_the_size_a_refused_request_reports() {
        let mut h = axum::http::HeaderMap::new();
        assert_eq!(declared_content_length(&h), None, "chunked states nothing");
        h.insert("content-length", "33701437".parse().unwrap());
        assert_eq!(declared_content_length(&h), Some(33_701_437));
        // A garbled header is "not stated", not a zero that reads as an empty
        // request — the one thing a 413 row must not say.
        h.insert("content-length", "lots".parse().unwrap());
        assert_eq!(declared_content_length(&h), None);
        h.insert("content-length", "-1".parse().unwrap());
        assert_eq!(declared_content_length(&h), None);
    }

    /// The refused request keeps its attribution: the declared size, the
    /// session the headers name, and the agent the key belongs to. Before this,
    /// every one of them was NULL or zero on a 413 row, which is precisely the
    /// population a reader looking for "what hit the wall" wants.
    #[tokio::test]
    async fn an_oversize_request_is_logged_with_its_agent_size_and_session() {
        use axum::body::Body;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(dir.path().join("t.db")).unwrap();
        store
            .insert_provider(&crate::store::Provider {
                id: "p-claude".into(),
                name: "p".into(),
                catalog_id: None,
                prices: None,
                protocol: crate::store::Protocol::Anthropic,
                base_url: "http://127.0.0.1:1".into(),
                openai_wire: Default::default(),
                api_path: None,
                endpoints: Vec::new(),
                api_key: Some("sk-x".into()),
                model_default: None,
                billing: crate::store::Billing::Metered,
                period_limit: None,
                limit_unit: None,
                plan_query: None,
                plan_limits: None,
                timeout_secs: None,
                retries: None,
                headers: None,
                reset_period: None,
                enabled: true,
                created_at: crate::store::now_rfc3339(),
                updated_at: crate::store::now_rfc3339(),
                proxy: None,
            })
            .unwrap();
        store
            .upsert_binding(&crate::store::Binding {
                agent: "claude".into(),
                provider_id: "p-claude".into(),
                priority: 0,
                weight: 1,
                win_start: None,
                win_end: None,
                enabled: true,
            })
            .unwrap();
        // The store here is opened directly by the test: this never touches an
        // installed database, and `Store::open` on a fresh temp path migrates
        // only that file.
        store
            .upsert_client_key("kw-ag-claude-abc123", "claude")
            .unwrap();
        let state = Arc::new(GatewayState::new(store).unwrap());

        // One byte over the cap, declared honestly — the shape the report's
        // curl repro sends.
        let over = crate::server::DEFAULT_MAX_BODY_BYTES + 1;
        let mut request = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("Authorization", "Bearer kw-ag-claude-abc123")
            .header("x-session-id", "ses-413")
            .header("content-length", over.to_string());
        request = request.header("content-type", "application/json");
        let body = Body::from(vec![b'x'; over]);
        let request = request.body(body).unwrap();

        let response = data_plane_router(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // The client-side message names the ceiling that stopped it and the
        // setting that moves it. "length limit exceeded" was the whole of what
        // a refused agent saw, which is a wall with no height.
        let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("32 MiB"), "the cap is stated: {message}");
        assert!(message.contains("max_body_bytes"), "the way out is named");
        assert_eq!(body["error"]["type"], "body_too_large");

        let (rows, _total) = state
            .store
            .list_request_logs(1, 10, crate::store::RequestLogFilter::default())
            .unwrap();
        assert_eq!(rows.len(), 1, "the refusal is recorded");
        let row = &rows[0];
        assert_eq!(row.status_code, 413);
        assert_eq!(row.error_kind.as_deref(), Some("body_too_large"));
        assert_eq!(row.agent.as_deref(), Some("claude"), "the key was minted");
        assert_eq!(row.session_id.as_deref(), Some("ses-413"));
        assert_eq!(
            row.request_size, over as i64,
            "the declared length stands in"
        );
        assert_eq!(row.latency_ms, None, "nothing was forwarded");
        // The row carries the same sentence the client got, so a reader who
        // starts from the log is not sent to a different explanation.
        assert!(
            row.error_message
                .as_deref()
                .unwrap_or("")
                .contains("32 MiB"),
            "the row names the cap too"
        );
    }

    /// A body the client compressed is refused, not passed through and not
    /// silently read as binary. The report found gzip reaching the upstream as
    /// raw bytes (a 400 the operator could not attribute) and the session hint,
    /// the model and the allowlist all reading nothing; a 415 says why.
    #[tokio::test]
    async fn a_content_encoded_body_is_refused_before_it_is_read() {
        use axum::body::Body;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(dir.path().join("t.db")).unwrap();
        // The key gate runs first (401 beats 415), so the test has to be
        // somebody the gateway knows before the encoding matters.
        store
            .upsert_client_key("kw-ag-claude-abc123", "claude")
            .unwrap();
        let state = Arc::new(GatewayState::new(store).unwrap());

        let mut request = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("Authorization", "Bearer kw-ag-claude-abc123")
            .header("content-encoding", "gzip");
        request = request.header("content-type", "application/json");
        // Deliberately not valid gzip: the refusal must happen without reading
        // it, which is the whole point — a body the gateway cannot decode is
        // not one it should spend memory on first.
        let request = request.body(Body::from(vec![0u8; 1024])).unwrap();

        let response = data_plane_router(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["type"], "unsupported_content_encoding");
        assert!(body["error"]["message"].as_str().unwrap().contains("gzip"));

        // The refusal is in the log, and it carries the declared size.
        let (rows, _) = state
            .store
            .list_request_logs(1, 10, crate::store::RequestLogFilter::default())
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status_code, 415);
        assert_eq!(
            rows[0].error_kind.as_deref(),
            Some("unsupported_content_encoding")
        );
    }

    #[test]
    fn only_a_real_coding_is_refused() {
        let mut h = axum::http::HeaderMap::new();
        assert_eq!(unsupported_content_encoding(&h), None, "absent is identity");
        h.insert("content-encoding", "identity".parse().unwrap());
        assert_eq!(unsupported_content_encoding(&h), None);
        h.insert("content-encoding", "  ".parse().unwrap());
        assert_eq!(unsupported_content_encoding(&h), None);
        h.insert("content-encoding", "br".parse().unwrap());
        assert_eq!(unsupported_content_encoding(&h).as_deref(), Some("br"));
    }

    /// The message says the ceiling in the unit a person reads it in, and the
    /// exact form matters: a multiple of a MiB stays an integer, and a
    /// configured ceiling that is not one keeps a digit rather than rounding
    /// into a number the config does not contain.
    #[test]
    fn a_body_size_is_stated_in_the_unit_it_is_read_in() {
        assert_eq!(human_bytes(32 * 1024 * 1024), "32 MiB");
        assert_eq!(human_bytes(256 * 1024 * 1024), "256 MiB");
        assert_eq!(human_bytes(1024 * 1024), "1 MiB");
        // Between the round numbers: one decimal, so the figure still matches
        // what the operator typed into `max_body_bytes`.
        assert_eq!(human_bytes(3 * 1024 * 1024 / 2), "1.5 MiB");
        assert_eq!(human_bytes(100 * 1024 * 1024 + 512 * 1024), "100.5 MiB");
        // Undersized values (the floor is enforced above this, but the helper
        // must not print "0 MiB" for anything it is handed).
        assert_eq!(human_bytes(96 * 1024), "96 KiB");
        assert_eq!(human_bytes(0), "0 bytes");
    }

    /// `to_bytes` reports the cap and a broken transfer as the same error. The
    /// two answers differ: a body that crossed the wall is 413, a connection
    /// that died is 400 — and only the first is the client's to fix.
    #[tokio::test]
    async fn a_broken_transfer_is_not_told_it_was_too_large() {
        use axum::body::Body;

        // A body that errors part-way through, as a dropped connection does.
        let broken = Body::from_stream(futures_util::stream::iter(vec![
            Ok::<_, std::io::Error>(b"{\"messages\":".to_vec()),
            Err(std::io::Error::other("connection reset")),
        ]));
        let err = axum::body::to_bytes(broken, crate::server::DEFAULT_MAX_BODY_BYTES)
            .await
            .expect_err("the stream errors");
        assert!(!over_the_cap(&err), "a broken transfer is not a cap hit");

        // And the cap itself is recognised, which is what makes the check
        // above more than "always false".
        let oversized = Body::from(vec![b'x'; 64]);
        let err = axum::body::to_bytes(oversized, 32)
            .await
            .expect_err("the body is over the limit");
        assert!(over_the_cap(&err), "crossing the cap is a cap hit");
    }

    /// The cap is the operator's, and raising it is the whole point: a body the
    /// built-in 32 MiB refuses, a 64 MiB install accepts. Asserted on the
    /// admission decision (the status), not on whether it reaches a provider —
    /// the stub upstream does not exist here, and what the wall does is the
    /// claim.
    #[tokio::test]
    async fn a_raised_cap_admits_a_body_the_default_refuses() {
        use axum::body::Body;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(dir.path().join("t.db")).unwrap();
        store
            .save_body_limit_config(&crate::store::BodyLimitConfig {
                max_body_bytes: Some(64 * 1024 * 1024),
            })
            .unwrap();
        let state = Arc::new(GatewayState::new(store).unwrap());
        assert_eq!(state.max_body_bytes(), 64 * 1024 * 1024);

        let over = crate::server::DEFAULT_MAX_BODY_BYTES + 1;
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("content-type", "application/json");
        let request = request.body(Body::from(vec![b'x'; over])).unwrap();
        let response = data_plane_router(state.clone())
            .oneshot(request)
            .await
            .unwrap();

        // Past the wall, the next refusal is the missing key — which is how a
        // 401 proves the body was admitted rather than that nothing happened.
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "64 MiB admitted a 32 MiB+1 body"
        );
        let (rows, _) = state
            .store
            .list_request_logs(1, 10, crate::store::RequestLogFilter::default())
            .unwrap();
        assert!(
            rows.iter().all(|r| r.status_code != 413),
            "no 413 was written: {rows:?}"
        );
    }
}

// ── Where this plane listens ──

/// Environment variable naming the **interface** the data plane binds.
///
/// Unset — the default, and every install today — is loopback: the agents on
/// this machine, and nobody else's. Set it to a private address so agents on
/// *another* machine can reach the gateway they were taken over by
/// (the client used to compose `http://<the far host>:<port>` while this listener
/// was
/// bound to `127.0.0.1`, so the address it wrote answered nothing).
///
/// The value is an **IP address, not `host:port`** — unlike its admin-plane
/// sibling. The port has its own variable, [`DATA_PORT_ENV`], because the port
/// is also what `/status` reports and what a client composes an agent's URL
/// from; two sources for one number is how they come to disagree.
pub const DATA_ADDR_ENV: &str = "KIWANO_DATA_ADDR";

/// Environment variable an operator sets to say they mean `0.0.0.0` here too.
///
/// **Deliberately separate from the admin plane's.** That one is about
/// credentials; this listener carries the requests and responses themselves —
/// prompts and completions, in the clear, because there is no TLS
/// Someone who has decided their admin plane may
/// face the network has not thereby decided that this one may.
pub const DATA_ALLOW_ANY_ENV: &str = "KIWANO_DATA_ALLOW_ANY";

/// The port, when nothing names one.
pub const DATA_PORT_ENV: &str = "KIWANO_DATA_PORT";

/// The address the data plane listens on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataAddr {
    pub addr: std::net::SocketAddr,
}

/// Why a configured bind address was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum DataAddrError {
    /// Not an IP address at all.
    Unparseable { value: String, detail: String },
    /// Reachable from anywhere, and nobody said that was meant.
    TooPublic { addr: std::net::IpAddr },
}

impl std::fmt::Display for DataAddrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unparseable { value, detail } => write!(
                f,
                "{DATA_ADDR_ENV} = \"{value}\" is not an address: {detail}"
            ),
            Self::TooPublic { addr } => write!(
                f,
                "{DATA_ADDR_ENV} = {addr} is reachable from any network, and this is the plane \
                 your prompts and completions travel through — in the clear, since Kiwano does \
                 not do TLS. Binding it where anyone can reach it is a decision rather than a \
                 default: set {DATA_ALLOW_ANY_ENV}=1 if that is what you mean, or bind a private \
                 address (or put the daemon on a VPN)."
            ),
        }
    }
}

impl DataAddr {
    /// Resolve the bind address: `host` when given, loopback otherwise.
    ///
    /// `allow_any` is passed in rather than read here, so the decision is
    /// testable without an environment — the same shape the admin plane's
    /// resolver has, for the same reason.
    pub fn resolve(host: Option<&str>, port: u16, allow_any: bool) -> Result<Self, DataAddrError> {
        let ip = match host.map(str::trim).filter(|v| !v.is_empty()) {
            Some(value) => {
                value
                    .parse::<std::net::IpAddr>()
                    .map_err(|e| DataAddrError::Unparseable {
                        value: value.to_string(),
                        detail: format!(
                            "{e} (expected an IP address, e.g. 100.64.0.5 — the port is \
                         {DATA_PORT_ENV})"
                        ),
                    })?
            }
            None => std::net::IpAddr::from([127, 0, 0, 1]),
        };
        if !super::is_private_bind_target(ip) && !allow_any {
            return Err(DataAddrError::TooPublic { addr: ip });
        }
        Ok(Self {
            addr: std::net::SocketAddr::new(ip, port),
        })
    }

    /// [`resolve`](Self::resolve) against the real environment.
    pub fn from_env(port: u16) -> Result<Self, DataAddrError> {
        let value = std::env::var(DATA_ADDR_ENV).ok();
        let allow_any = std::env::var(DATA_ALLOW_ANY_ENV)
            .map(|v| !v.trim().is_empty() && v.trim() != "0")
            .unwrap_or(false);
        Self::resolve(value.as_deref(), port, allow_any)
    }
}

#[cfg(test)]
mod data_addr_tests {
    use super::*;

    /// The data plane's bind address follows the admin plane's rule, and this is
    /// the half of it that matters: what a *different* plane's switch says about
    /// this one.
    ///
    /// Nothing here checks who connects — this plane's inbound auth is the
    /// placeholder key. What it checks is the address reaching further than the
    /// operator meant, and it is the same one-character mistake (`0.0.0.0`) with
    /// a different thing behind it.
    #[test]
    fn the_data_plane_binds_a_private_address_or_nothing_at_all() {
        // Unconfigured: loopback, which is every install today.
        assert_eq!(
            DataAddr::resolve(None, 8317, false),
            Ok(DataAddr {
                addr: "127.0.0.1:8317".parse().unwrap()
            })
        );
        assert_eq!(
            DataAddr::resolve(Some("   "), 8317, false),
            Ok(DataAddr {
                addr: "127.0.0.1:8317".parse().unwrap()
            })
        );

        // The home network and the tailnet, which is the case that exists.
        for (host, expected) in [
            ("192.168.1.5", "192.168.1.5:8317"),
            ("10.0.0.7", "10.0.0.7:8317"),
            ("100.101.102.103", "100.101.102.103:8317"), // tailnet
            ("::1", "[::1]:8317"),
            ("fd7a:115c:a1e0::1", "[fd7a:115c:a1e0::1]:8317"), // tailnet, v6
        ] {
            assert_eq!(
                DataAddr::resolve(Some(host), 8317, false),
                Ok(DataAddr {
                    addr: expected.parse().unwrap()
                }),
                "{host} should be bindable without the second switch"
            );
        }

        // All-interfaces and public addresses need it.
        for host in ["0.0.0.0", "::", "203.0.113.9"] {
            assert_eq!(
                DataAddr::resolve(Some(host), 8317, false),
                Err(DataAddrError::TooPublic {
                    addr: host.parse().unwrap()
                }),
                "{host} should need the second switch"
            );
            assert!(DataAddr::resolve(Some(host), 8317, true).is_ok());
        }

        // The port is not part of this value, and saying so is the refusal: the
        // admin plane takes `host:port`, and writing that here is the mistake
        // worth catching by name rather than by a mysterious parse failure.
        let err = DataAddr::resolve(Some("100.64.0.5:8317"), 8317, false).unwrap_err();
        let message = err.to_string();
        assert!(message.contains(DATA_ADDR_ENV), "{message}");
        assert!(message.contains(DATA_PORT_ENV), "{message}");
        assert!(message.contains("100.64.0.5"), "{message}");
    }

    /// The refusal names **this** plane's cost, not the admin plane's.
    ///
    /// They are the same rule with different stakes: one exposes credentials,
    /// the other the prompts and completions themselves. A shared message would
    /// have to pick one of them to be wrong about, which is why the two switches
    /// and the two sentences are separate even though the predicate is shared.
    #[test]
    fn the_refusal_says_what_this_plane_exposes() {
        let message = DataAddr::resolve(Some("203.0.113.9"), 8317, false)
            .unwrap_err()
            .to_string();
        assert!(message.contains(DATA_ALLOW_ANY_ENV), "{message}");
        assert!(message.contains("prompts"), "{message}");
        assert!(
            !message.contains(&kiwanod_admin_allow_any()),
            "the data plane must not tell an operator to set the admin plane's \
             switch: one decision does not imply the other. {message}"
        );
    }

    /// The admin plane's switch, spelled here so the assertion above cannot
    /// drift from it silently.
    fn kiwanod_admin_allow_any() -> String {
        crate::server::ADMIN_ALLOW_ANY_ENV.to_string()
    }
}
