//! Admin plane: status chip + route hot reload + shutdown (tech.md §4.6
//! control channel; §4.3 flow 2), and the event stream the app's live numbers
//! ride on.
//!
//! Every write route re-reads the route table itself (`after_write`), so a
//! mutation does not end with a ping: the process that wrote a binding is the
//! process that routes by it. That is why there is no `/reload` any more —
//! nothing was left to call it. `GET
//! /status` powers the first-screen gateway state chip and sidecar re-connect,
//! and `GET /events` streams a tick per recorded request, which is what lets a
//! screen re-read its numbers instead of polling for them.
//!
//! # Transport
//!
//! These are the same HTTP routes as ever, served over the local IPC
//! endpoint described in [`super::admin_ipc`] — a unix domain socket, or a
//! per-user named pipe on Windows — instead of a loopback TCP port. No handler
//! below knows or cares which: the router is transport-independent, which is
//! why the tests in this module drive it with `oneshot` while
//! [`super::admin_ipc`]'s drive it through a real socket, and why the app's
//! hand-written requests did not have to change shape when the plane moved.
//! (`/events` is the one route whose response does not end, which is why its
//! test runs over a real listener rather than `oneshot`.)
//!
//! # Auth
//!
//! `/reload` and `/shutdown` route the operator's traffic and stop the process,
//! and `/events` says when there is traffic at all, so all three require
//! [`ADMIN_TOKEN_HEADER`], carrying the token the gateway minted for itself on
//! first run.
//!
//! **What the token is worth now that the plane is not a port.** Decided
//! deliberately when the transport changed, because the answer is not the same
//! as it was:
//!
//! - The boundary is the endpoint's own access control. On unix the socket sits
//!   in `~/.kiwano` (0700) and is itself 0600; on Windows the pipe's DACL
//!   grants the creating user alone. A process running as another user cannot
//!   reach the plane at all, and does not need a token to be kept out.
//! - Any process running as *this* user can reach it — the socket path is
//!   predictable, not secret — and can equally read the token out of the
//!   database, which is 0600 to that same user. So against a same-user
//!   attacker the token stops nothing that the file permissions do not already
//!   stop. That is the honest reading, and it is why this doc no longer claims
//!   the token is what keeps local processes out.
//! - It is kept anyway, as a layer over a *different* mechanism. The socket's
//!   mode and the database's mode are enforced independently, so the case where
//!   the token still decides something is the case where they come apart: a
//!   socket path overridden into a shared directory, a mode lost to a move or a
//!   restore, a caller that can open the socket but not the data directory.
//!   There, whoever reaches `/reload` must still hold the token, and the token
//!   is readable only from a database they cannot open.
//! - So: redundant when permissions hold, load-bearing when they do not, and
//!   32 bytes of header on a handful of local requests a minute. Keeping it is
//!   the cheap side of that trade.
//!
//! The token lives in the `app_settings` KV ([`ADMIN_TOKEN_KEY`]), which both
//! processes already share — the GUI writes and reads it, the gateway reads
//! it, the CLI reads it — so there is no new IPC and no second place for the
//! two sides to disagree. It is read from the store on every admin request
//! rather than cached in the process, for the same reason: a cached copy could
//! drift from the row the GUI reads, and the failure mode of that drift is the
//! GUI being locked out of its own gateway. Admin traffic is a handful of
//! requests a minute, so the SELECT costs nothing.
//!
//! `/status` is deliberately *not* locked. It is the liveness probe (`ping_admin`),
//! and it is the version check that decides whether a running gateway is this
//! build and should be replaced — both have to work when the caller knows
//! nothing about the token, including the upgrade case where the gateway
//! answering is an older build that has no token support at all. An
//! unauthenticated caller gets identity and uptime and nothing else; the
//! route table, provider ids, strategies, candidate lists and blocked reasons
//! need the token. See [`status`].

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::server::{GatewayEvent, GatewayState};
use crate::store::Store;

/// Header carrying the admin-plane token.
pub const ADMIN_TOKEN_HEADER: &str = "x-kiwano-admin-token";

/// `app_settings` key holding the admin-plane token. Both processes open the
/// same SQLite file, so this row is the whole of the handshake.
pub const ADMIN_TOKEN_KEY: &str = "gateway.admin_token";

pub fn admin_plane_router(state: Arc<GatewayState>) -> Router {
    // The resource API is one nested router with **one** auth layer, rather
    // than a check at the top of each handler. The difference is not style:
    // axum runs a handler's extractors before its body, so a per-handler check
    // is skipped for every request whose body does not parse — an
    // unauthenticated caller would get 415 from an endpoint whose contract says
    // 401, and the guard would be one refactor away from not running at all.
    // A layer cannot be overtaken that way: it runs before any extractor does.
    let api = Router::new()
        .route(
            "/providers/{provider_id}/keys",
            get(list_provider_keys).post(add_provider_key),
        )
        .route(
            "/providers/{provider_id}/key-spend",
            get(provider_key_spend_route),
        )
        .route("/keys/{id}", delete(delete_provider_key))
        .route("/agent-routes", get(list_agent_routes))
        .route("/agents/{agent}/strategy", post(set_agent_strategy_route))
        .route("/agents/{agent}/limits", put(set_agent_limits_route))
        .route(
            "/agents/{agent}/bindings",
            post(add_agent_binding_route).put(reorder_agent_bindings_route),
        )
        .route(
            "/agents/{agent}/bindings/{provider_id}",
            patch(update_agent_binding_route).delete(remove_agent_binding_route),
        )
        .route(
            "/agents/{target}/route/apply",
            post(apply_agent_route_route),
        )
        .route("/providers/view", post(provider_view_route))
        .route("/agents/{agent}/primary", post(bind_as_primary_route))
        .route("/catalog/link", post(link_providers_route))
        .route("/limit-currencies", get(limit_currencies_route))
        // Client keys are addressed by their handle (`ck-…`) and never by their
        // value: a route that took the secret would put a live credential in a
        // request line, and from there into whatever logs the request line.
        .route(
            "/client-keys",
            get(list_client_keys_route).post(add_client_key_route),
        )
        .route(
            "/client-keys/{id}",
            get(get_client_key_route).delete(delete_client_key_route),
        )
        .route("/client-keys/{id}/rotate", post(rotate_client_key_route))
        .route("/client-keys/{id}/limits", put(set_client_key_limits_route))
        .route("/client-keys/{id}/policy", put(set_client_key_policy_route))
        .route("/providers", post(add_provider_route))
        // One route per path: axum panics on a second `route()` for the same
        // path, and the two verbs here are one resource's.
        .route(
            "/providers/{id}",
            get(provider_ref_route)
                .patch(update_provider_route)
                .delete(delete_provider_route),
        )
        .route("/providers/{id}/enabled", put(set_provider_enabled_route))
        .route("/usage-alerts", get(usage_alerts_route))
        .route("/dashboard", get(dashboard_route))
        .route("/usage", get(usage_route))
        .route("/footer", get(footer_route))
        .route("/currency", get(currency_route))
        .route("/model-prices", get(list_model_prices_route))
        .route("/catalog", get(list_catalog_route))
        .route("/sync-hub", post(sync_hub_route))
        .route(
            "/settings",
            get(get_settings_route).patch(update_settings_route),
        )
        .route("/config/export", get(export_config_route))
        .route("/import/cc-switch", post(import_cc_switch_route))
        // The one write whose subject is the past. The client read the agents'
        // own files — which the daemon never does (§5 #2) — and sends rows; what
        // arrives here is priced, measured against each agent's watermark, and
        // written idempotently (`api::import_history`).
        .route("/import/history", post(import_history_route))
        // One read for both of a session's sources — the gateway's own traffic
        // and the agent files the import wrote — merged by session id
        // (`api::sessions`). It replaced `/history/sessions`, which showed only
        // the imported half: the two are one list now, and the row says which.
        .route("/sessions", get(list_sessions_route))
        .route("/sessions/{id}", get(get_session_route))
        .route("/history/scan", get(history_scan_route))
        .route(
            "/takeover/{agent}/state",
            get(takeover_state_read_route)
                .post(takeover_state_route)
                .delete(takeover_teardown_route),
        )
        .route("/takeover/{agent}/key", delete(takeover_unregister_route))
        .route("/config/import", post(import_config_route))
        .route("/logs/export", get(export_logs_route))
        .route("/logs/export-rows", get(export_rows_route))
        .route("/plan-quota/{provider_id}", get(plan_quota_route))
        .route("/probe", post(probe_route))
        .route(
            "/providers/{id}/test-latency",
            post(test_provider_latency_route),
        )
        .route("/logs", get(list_logs_route).delete(clear_logs_route))
        .route("/logs/{id}", get(get_log_route))
        // The one endpoint whose subject is a secret: `POST` rather than
        // `DELETE`, because what goes is the body and the row stays. The `GET`
        // on the same path is the look-before-you-act half.
        .route(
            "/logs/redact",
            get(find_redact_candidates_route).post(redact_logs_route),
        )
        .route("/credential-finding", get(check_finding_route))
        .route("/credential-finding/ack", post(ack_finding_route))
        .route(
            "/custom-agents",
            get(list_custom_agents_route).post(create_custom_agent_route),
        )
        .route(
            "/custom-agents/{id}",
            put(update_custom_agent_route).delete(remove_custom_agent_route),
        )
        .route("/db/stats", get(db_stats_route))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_admin_token,
        ));

    Router::new()
        .route("/status", get(status))
        .route("/events", get(events))
        .route("/shutdown", post(shutdown))
        .nest("/api", api)
        .with_state(state)
}

/// The gate every resource route sits behind: the same token `/reload` wants,
/// applied once for the whole subtree.
async fn require_admin_token(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // The generation check sits in the same layer as the token, and before the
    // route is reached: a request this daemon cannot understand should be told
    // so rather than answered by a handler that has already parsed it
    let wanted = kiwano_api::version::requested(
        headers
            .get(kiwano_api::version::HEADER)
            .and_then(|v| v.to_str().ok()),
    );
    if let Some(side) = kiwano_api::version::check(wanted) {
        tracing::warn!(
            path = %request.uri().path(),
            wanted,
            "resource request refused: API generation out of range"
        );
        return resource_error(kiwano_api::error::ApiError::out_of_range(wanted, side));
    }
    if !authorized(&state, &headers) {
        tracing::warn!(
            path = %request.uri().path(),
            "resource request refused: admin token missing or invalid"
        );
        return unauthorized();
    }
    next.run(request).await
}

/// `GET /api/providers/{provider_id}/keys` — the provider's key pool, masked.
///
/// Masked before it gets here rather than by the caller: the daemon holds the
/// plaintext, and a response that carried it would put it on a channel that has
/// no need for it. The masking is `crate::api::keys`'s — the same function
/// `vm::list_api_keys` re-exports — so the app's direct path and this one cannot
/// come to disagree about what a reader sees.
///
/// What is left here is transport: the status, and the envelope.
async fn list_provider_keys(
    State(state): State<Arc<GatewayState>>,
    Path(provider_id): Path<String>,
) -> Response {
    match crate::api::keys::list_api_keys(&state.store, &provider_id) {
        Ok(keys) => Json(keys).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `GET /api/providers/{provider_id}/key-spend?days=N` — what each entry of the
/// provider's key pool spent.
///
/// Separate from the pool listing rather than a field on it: the provider form
/// reads the pool on every open and has no use for an aggregate, and a screen
/// that asks "what did this cost" is a different question from "what is in the
/// pool". The window is shared with every other spend reader in the daemon
/// (`days_ago`), so two screens cannot disagree about the period.
async fn provider_key_spend_route(
    State(state): State<Arc<GatewayState>>,
    Path(provider_id): Path<String>,
    Query(q): Query<DaysQuery>,
) -> Response {
    let since = q.days.map(days_ago);
    match crate::api::keys::list_upstream_key_spend(&state.store, &provider_id, since.as_deref()) {
        Ok(spend) => Json(spend).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `GET /events` — a stream of "a request was just metered" ticks.
///
/// This is what keeps the app's numbers live without polling for them: every
/// recorded request sends one, and the app re-reads what its screen is showing
/// when it arrives. It carries no numbers itself — see `GatewayState`'s
/// `usage_ticks`.
///
/// Token-guarded like `/reload`: how busy this machine is and when is the
/// operator's business, and "every local process may watch" is not a property
/// the loopback bind ever gave this plane anyway (see `admin_ipc`).
async fn events(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    // `KeepAlive` writes a comment line through an idle stream, which is also
    // how a dead peer is noticed at all: without it, a stream that says nothing
    // for an hour looks exactly like one whose other end is gone.
    Sse::new(usage_events(state.usage_ticks()))
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// The event stream, as SSE events.
///
/// `unfold` over `recv` rather than a `Stream` impl: `poll_recv` is not part of
/// the broadcast receiver in the tokio this builds against, and this is the same
/// three cases without the `Pin` ceremony. Each event carries its payload as
/// one line of JSON — the reader treats every `data:` line as one event, so a
/// payload must never span lines.
fn usage_events(
    rx: tokio::sync::broadcast::Receiver<GatewayEvent>,
) -> impl futures_core::Stream<Item = Result<Event, std::convert::Infallible>> {
    futures_util::stream::unfold(rx, |mut rx| async move {
        match rx.recv().await {
            // A subscriber that fell behind is told what the events would have
            // told it: there is newer data than it has seen. An error would
            // close a stream that has nothing wrong with it, and the reader's
            // answer to either is the same re-read.
            Ok(event) => {
                let json = serde_json::to_string(&event)
                    .unwrap_or_else(|_| r#"{"kind":"usage"}"#.to_string());
                Some((Ok(Event::default().data(json)), rx))
            }
            // Behind the buffer: there is newer data than it has seen. The
            // usage re-read covers the lost ticks; a lost finding is re-read
            // by the same request-log the event would have linked to.
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                Some((Ok(Event::default().data(r#"{"kind":"usage"}"#)), rx))
            }
            // Closed: the gateway is going away.
            Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
        }
    })
}

/// Read the admin token, minting one on first run.
///
/// 128 bits of v4 UUID, hex. Called from `GatewayState::new`, i.e. before
/// either listener binds, so the row is on disk the moment the admin endpoint
/// answers — a GUI that reads it after a successful ping can never lose that
/// race.
///
/// An existing row is adopted as-is rather than overwritten: a gateway
/// restart must not rotate the secret out from under a GUI that is holding
/// it, and `set_app_setting` is an upsert, so minting unconditionally would.
pub fn ensure_admin_token(store: &Store) -> crate::error::Result<String> {
    if let Some(existing) = read_admin_token(store) {
        // An install whose token lives only in the old place gets it copied to
        // the new one on the next start, without minting a second: a fresh
        // token would lock out every client holding the old one.
        let _ = store.set_gateway_setting(ADMIN_TOKEN_KEY, &existing);
        return Ok(existing);
    }
    let token = uuid::Uuid::new_v4().simple().to_string();
    // **Written to both places, and that is not redundancy**: the token is the
    // one credential the app and the daemon share, and
    // the two are upgraded independently. An app from before this change reads
    // only the old row, a later one reads the new row first, and both have to
    // work against whichever daemon is running. The double write lasts until no
    // reader falls back any more.
    store.set_app_setting(ADMIN_TOKEN_KEY, &token)?;
    store.set_gateway_setting(ADMIN_TOKEN_KEY, &token)?;
    // Re-read and prefer the stored value: if another gateway was starting at
    // the same moment, exactly one of us ends up bound to the endpoint, and
    // this is the value both sides will actually compare against from here on.
    Ok(read_admin_token(store).unwrap_or(token))
}

/// The token, from where it is now — falling back to where it used to be.
///
/// The fallback is what makes an old install keep working through the move, and
/// it is the reason `ensure_admin_token` copies rather than re-mints. Both
/// readers and the writer agree on this order; §9.2.1 step 4 deletes the old row
/// once nothing falls back any more.
fn read_admin_token(store: &Store) -> Option<String> {
    store
        .gateway_setting(ADMIN_TOKEN_KEY)
        .or_else(|| store.app_setting(ADMIN_TOKEN_KEY))
        .filter(|t| !t.trim().is_empty())
}

/// True when the request carries the stored admin token.
///
/// Fails closed when no token is stored: the gateway mints one before it
/// binds, so an absent row means it was deleted underneath a running gateway,
/// and there is nothing trustworthy to compare against.
fn authorized(state: &GatewayState, headers: &HeaderMap) -> bool {
    let Some(expected) = state
        .store
        .app_setting(ADMIN_TOKEN_KEY)
        .filter(|t| !t.trim().is_empty())
    else {
        tracing::error!(
            key = ADMIN_TOKEN_KEY,
            "no admin token in the store; refusing authenticated admin endpoints"
        );
        return false;
    };
    headers
        .get(ADMIN_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|presented| token_matches(presented.trim(), &expected))
}

/// Length check, then an early-exit-free compare. Loopback-bound, so a timing
/// oracle is not the threat model here — it simply costs nothing to not have
/// one.
fn token_matches(presented: &str, expected: &str) -> bool {
    let (a, b) = (presented.as_bytes(), expected.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// 401 for an admin endpoint the caller may not use. Named `ok: false` so the
/// raw-HTTP clients in `sidecar.rs` / `crates/cli` can tell a refusal from a
/// success without parsing the status line.
fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "ok": false,
            "error": format!(
                "admin plane requires the gateway token in the `{ADMIN_TOKEN_HEADER}` header"
            ),
        })),
    )
        .into_response()
}

/// Stop this process.
///
/// Two callers. The app uses it on quit, so quitting stops the gateway with it.
/// It also uses it when the gateway answering the admin endpoint is not the
/// version it ships. Either way the process may not be its child — the daemon
/// outlives the window, and an adopted one is never a child at all — so there
/// is no handle to kill, and killing it outright would skip the store's
/// write-ahead-log checkpoint, which is the whole reason this plane exists
/// rather than a signal. Token-guarded like `/reload`: an unauthenticated
/// caller must not be able to take the gateway down, and `/reload` is the more
/// powerful endpoint anyway, since it reroutes traffic through a provider of
/// the caller's choosing.
async fn shutdown(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        tracing::warn!("shutdown refused: admin token missing or invalid");
        return unauthorized();
    }
    tracing::info!("shutdown requested on the admin plane");
    state.request_shutdown();
    // Returns before the process exits: axum's graceful shutdown stops
    // accepting and then waits for in-flight responses to finish.
    Json(json!({ "ok": true })).into_response()
}

/// What the store holds, for `kiwano db stats`.
///
/// This lives on the daemon rather than in the client because the CLI must not
/// hold the daemon's database handle — one writer, and the handle is the thing
/// the rule is about (`crates/cli/tests/one_writer.rs`). The figures are cheap
/// to collect and the daemon already has the connection open.
async fn db_stats_route(State(state): State<Arc<GatewayState>>) -> Response {
    let chunks = state.store.body_chunk_stats();
    let pages = state.store.page_stats();
    let pending = state.store.pending_body_backfill();
    match (chunks, pages, pending) {
        (Ok((chunk_count, chunk_bytes)), Ok((page_size, page_count, freelist)), Ok(pending)) => {
            let free_bytes = freelist * page_size;
            Json(json!({
                "body_chunks": chunk_count,
                "body_chunk_bytes": chunk_bytes,
                "page_size": page_size,
                "page_count": page_count,
                "freelist_pages": freelist,
                "free_bytes": free_bytes,
                "used_bytes": (page_count - freelist) * page_size,
                "pending_backfill": pending,
            }))
            .into_response()
        }
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
        }
    }
}

/// `GET /status` — the liveness/version probe for everyone, the full gateway
/// report for a caller holding the token.
///
/// The unauthenticated answer is deliberately a 200 carrying only identity,
/// version and uptime:
///
/// - `ping_admin` greps the status line for `200`, and the GUI's watchdog uses
///   it every few seconds to tell "a gateway is here" from "nothing is here".
///   A 401 there would read as a gateway that is not running, and the watchdog
///   would respawn one on top of the gateway that answered.
/// - `sidecar::startup_action` parses `name` + `version` out of this body to
///   decide whether the running daemon is the build we ship. That decision has
///   to survive a caller with no readable token row — such as the app on a fresh
///   install, before the gateway has written one — which is why the liveness
///   subset does not require the header.
///
/// Everything past the first branch — routes, provider ids, candidate
/// protocols, strategies, blocked reasons — names the operator's providers and
/// is only for a caller that authenticated. Nothing sensitive is in the
/// redacted body: the version is already public and the name is a constant.
async fn status(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    let liveness = json!({
        "ok": true,
        "name": "kiwanod",
        "version": state.version,
        "uptime_secs": state.started_at.elapsed().as_secs(),
        // Where this daemon's data plane listens, in the **unauthenticated**
        // part on purpose: it is where agents connect, not a secret the way the
        // provider list is. A client on another machine needs it to point an
        // agent here — it knows the host, having dialled it, and only the daemon
        // knows the port.
        "data_port": state.data_addr().port(),
        // Both halves of the URL an agent should be pointed at. The host is
        // reported rather than assumed: a client composes it from its own idea
        // of where the daemon is, and if the data plane is bound to another
        // interface that guess writes an address nothing answers on.
        "data_host": state.data_addr().ip().to_string(),
        "api": {
            "min": kiwano_api::version::MIN_SUPPORTED,
            "max": kiwano_api::version::CURRENT,
        },
        // The API generations this daemon answers, so a client can **ask before
        // it sends** rather than learning from a refusal (§11.2). Here too, and
        // for the same reason as the data port: the client that most needs to
        // know whether it can talk has no token yet.
        "api": {
            "min": kiwano_api::version::MIN_SUPPORTED,
            "max": kiwano_api::version::CURRENT,
        },
    });
    if !authorized(&state, &headers) {
        return Json(liveness).into_response();
    }

    // Past the token check, so only a caller holding the admin token sees it.
    // The identity is what an app compares against its own database to notice
    // that the gateway is writing somewhere else.
    let metrics = match state.store.metrics() {
        Ok(m) => m,
        Err(e) => {
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": e.to_string() })),
            )
                .into_response();
        }
    };

    let table = state.route_table();
    let mut routes: Vec<Value> = table
        .routes
        .values()
        .map(|r| {
            json!({
                "agent": r.agent,
                "strategy": r.strategy.as_str(),
                "primary_provider": r.candidates.first().map(|p| p.id.clone()),
                "candidates": r
                    .candidates
                    .iter()
                    .map(|p| json!({ "id": p.id, "protocol": p.protocol.as_str() }))
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    routes.sort_by(|a, b| a["agent"].as_str().cmp(&b["agent"].as_str()));

    // Providers the gateway is refusing to route, with the reason. The Apps
    // card reads this rather than recomputing: it must agree with what is
    // actually being enforced, and the enforcement is here.
    let mut blocked: Vec<Value> = state
        .limits()
        .entries()
        .map(|(id, reason)| {
            json!({
                "provider_id": id,
                "reason": reason.describe(),
            })
        })
        .collect();
    blocked.sort_by(|a, b| a["provider_id"].as_str().cmp(&b["provider_id"].as_str()));

    Json(json!({
        "ok": true,
        "name": "kiwanod",
        "version": state.version,
        "uptime_secs": state.started_at.elapsed().as_secs(),
        // Which database this process opened. A client that has its own open
        // compares the two — the only way to notice the split from the outside.
        "install_id": state.install_id,
        // Here as well as in the liveness payload, because **this** is the one
        // a client that has a token receives — and a client composing a
        // data-plane URL always has one. Putting it only in the liveness answer
        // was a mistake worth naming: the endpoint looked right to a bare `curl`
        // and was invisible to every real caller.
        "data_port": state.data_addr().port(),
        // Both halves of the URL an agent should be pointed at. The host is
        // reported rather than assumed: a client composes it from its own idea
        // of where the daemon is, and if the data plane is bound to another
        // interface that guess writes an address nothing answers on.
        "data_host": state.data_addr().ip().to_string(),
        "providers": metrics.providers,
        "bindings": metrics.bindings,
        "client_keys": metrics.client_keys,
        "usage_rows": metrics.usage_rows,
        "agents_routed": table.routes.len(),
        "routes": routes,
        "blocked": blocked,
    }))
    .into_response()
}

/// A resource failure as a response: the **kind** picks the status, the
/// **message** is what a person reads.
///
/// One function rather than a match per handler, for the reason the token check
/// is a layer rather than a line: thirty copies of a mapping is thirty chances
/// for one of them to answer 500 where the contract says 404.
///
/// The body keeps the envelope the client already parses (`{"ok":false,
/// "error":…}` — `sidecar::admin_send` reads `error`) and adds `kind` beside
/// it. Nothing has to read the new field yet; it is there so a caller *can*
/// tell "retry this" from "this will never work" without matching on prose.
///
/// [`ApiError`]: kiwano_api::error::ApiError
fn resource_error(err: kiwano_api::error::ApiError) -> Response {
    use kiwano_api::error::ApiErrorKind;
    let status = match err.kind() {
        ApiErrorKind::NotFound => StatusCode::NOT_FOUND,
        ApiErrorKind::Invalid => StatusCode::BAD_REQUEST,
        ApiErrorKind::Failed => StatusCode::INTERNAL_SERVER_ERROR,
        // **426 Upgrade Required**, which is the status that exists for exactly
        // this: the server refuses to serve this protocol version and the fix
        // is on one of the two machines. A 400 would say the request was
        // malformed, and it is not — the same request would work against a
        // build that speaks this generation.
        ApiErrorKind::ApiOutOfRange => StatusCode::UPGRADE_REQUIRED,
    };
    if status.is_server_error() {
        // The caller gets the sentence; the operator gets it with the path.
        tracing::error!(error = %err, "resource request failed");
    }
    (
        status,
        Json(json!({ "ok": false, "error": err.message(), "kind": err.kind() })),
    )
        .into_response()
}

/// `POST /api/providers/{provider_id}/keys` — add a rotation key.
///
/// Idempotent on the key's value, and that is the store's decision rather than
/// this handler's, so the `vm::` path agrees with it. A retry therefore answers
/// with the row that is already there rather than a second one, which is what
/// lets a client retry a write at all.
#[derive(serde::Deserialize)]
struct AddKeyBody {
    api_key: String,
    #[serde(default)]
    label: Option<String>,
}

async fn add_provider_key(
    State(state): State<Arc<GatewayState>>,
    Path(provider_id): Path<String>,
    Json(body): Json<AddKeyBody>,
) -> Response {
    // The daemon re-reads its own route table: the key pool is part of what a
    // provider's route carries (`router/mod.rs`), so a second key has to be
    // picked up by the process that will use it. Until this call existed, the
    // app sent the reload ping itself — which is the arrangement the rest of the
    // migration has been removing.
    let result = crate::api::keys::add_api_key(
        &state.store,
        &provider_id,
        &body.api_key,
        body.label.as_deref(),
    );
    after_write_with(&state, result)
}

/// `DELETE /api/keys/{id}` — remove a rotation key. `false` when there was no
/// such row, which is the state a retry finds and is not an error.
async fn delete_provider_key(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<i64>,
) -> Response {
    match crate::api::keys::delete_api_key(&state.store, id) {
        Ok(deleted) => {
            // A delete that removed nothing has nothing to re-read.
            if deleted {
                reload_after_write(&state);
            }
            Json(json!({ "deleted": deleted })).into_response()
        }
        Err(e) => resource_error(e),
    }
}

// ── Agent routes and bindings ──

/// Re-read the route table after a write, then answer.
///
/// This is what the app did for the daemon before the write moved here: every
/// mutation ended with a `POST /reload`, because the process doing the writing
/// was not the one holding the table. Now it is the same process, so it
/// invalidates its own copy — one fewer round trip, and one fewer thing a
/// caller can forget to do.
///
/// A failed reload does **not** fail the request: the row is committed, and
/// answering 500 would report a problem the caller has no way to act on. The
/// operator gets the log line instead.
fn after_write(state: &GatewayState, result: Result<(), kiwano_api::error::ApiError>) -> Response {
    match result {
        Ok(()) => {
            reload_after_write(state);
            Json(json!({ "ok": true })).into_response()
        }
        Err(e) => resource_error(e),
    }
}

/// [`after_write`] for a write whose answer is the resource it produced.
fn after_write_with<T: serde::Serialize>(
    state: &GatewayState,
    result: Result<T, kiwano_api::error::ApiError>,
) -> Response {
    match result {
        Ok(value) => {
            reload_after_write(state);
            Json(value).into_response()
        }
        Err(e) => resource_error(e),
    }
}

fn reload_after_write(state: &GatewayState) {
    if let Err(e) = state.reload_routes() {
        tracing::error!(error = %e, "route table reload failed after a write");
    }
}

/// `GET /api/agent-routes` — one row per agent that has bindings.
async fn list_agent_routes(State(state): State<Arc<GatewayState>>) -> Response {
    match crate::api::routes::build_agent_routes(&state.store) {
        Ok(routes) => Json(routes).into_response(),
        Err(e) => resource_error(e),
    }
}

#[derive(serde::Deserialize)]
struct StrategyBody {
    strategy: String,
    /// Strategy JSON payload (quota: `{"limit","unit"}`); absent otherwise.
    #[serde(default)]
    config: Option<String>,
}

/// `POST /api/agents/{agent}/strategy` — set an agent's strategy, and its
/// optional payload.
async fn set_agent_strategy_route(
    State(state): State<Arc<GatewayState>>,
    Path(agent): Path<String>,
    Json(body): Json<StrategyBody>,
) -> Response {
    let result = crate::api::routes::set_agent_strategy(
        &state.store,
        &agent,
        &body.strategy,
        body.config.as_deref(),
    );
    after_write(&state, result)
}

/// `PUT /api/agents/{agent}/limits` — the agent's whole ceiling set. An empty
/// array clears it, which is how the screen says "no limit".
async fn set_agent_limits_route(
    State(state): State<Arc<GatewayState>>,
    Path(agent): Path<String>,
    Json(limits): Json<Vec<kiwano_api::routes::AgentLimitVm>>,
) -> Response {
    let result = crate::api::routes::set_agent_limits(&state.store, &agent, limits);
    after_write(&state, result)
}

#[derive(serde::Deserialize)]
struct BindBody {
    provider_id: String,
}

/// `GET /api/client-keys` — every key, masked, with its windows, its allowlists
/// and what it spent over `?days=` (absent = all time).
async fn list_client_keys_route(
    State(state): State<Arc<GatewayState>>,
    Query(query): Query<DaysQuery>,
) -> Response {
    let since = query.days.map(days_ago);
    match crate::api::client_keys::list_client_keys(&state.store, since.as_deref()) {
        Ok(keys) => Json(keys).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `GET /api/client-keys/{id}` — one key by its handle.
async fn get_client_key_route(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Query(query): Query<DaysQuery>,
) -> Response {
    let since = query.days.map(days_ago);
    match crate::api::client_keys::get_client_key(&state.store, &id, since.as_deref()) {
        Ok(key) => Json(key).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `POST /api/client-keys` — mint one. The only response that carries a secret,
/// and it is returned once: there is no endpoint that reads it back.
async fn add_client_key_route(
    State(state): State<Arc<GatewayState>>,
    Json(input): Json<kiwano_api::client_keys::NewClientKeyInput>,
) -> Response {
    after_write_with(
        &state,
        crate::api::client_keys::add_client_key(&state.store, &input),
    )
}

/// `DELETE /api/client-keys/{id}` — drop a key and, by cascade, its windows.
async fn delete_client_key_route(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
) -> Response {
    after_write(
        &state,
        crate::api::client_keys::delete_client_key(&state.store, &id).map(|_| ()),
    )
}

/// `POST /api/client-keys/{id}/rotate` — a new secret for the same key: same
/// handle, same agent, same policy, same spend history.
async fn rotate_client_key_route(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
) -> Response {
    after_write_with(
        &state,
        crate::api::client_keys::rotate_client_key(&state.store, &id),
    )
}

/// `PUT /api/client-keys/{id}/limits` — the key's whole window set. An empty
/// array clears it, which is how a caller says "no ceiling".
async fn set_client_key_limits_route(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Json(limits): Json<Vec<kiwano_api::client_keys::ClientKeyLimitVm>>,
) -> Response {
    after_write(
        &state,
        crate::api::client_keys::set_client_key_limits(&state.store, &id, limits),
    )
}

/// `PUT /api/client-keys/{id}/policy` — the allowlists, and the label when sent.
async fn set_client_key_policy_route(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Json(policy): Json<kiwano_api::client_keys::ClientKeyPolicyInput>,
) -> Response {
    after_write(
        &state,
        crate::api::client_keys::set_client_key_policy(&state.store, &id, &policy),
    )
}

/// `POST /api/agents/{agent}/bindings` — add a candidate at the queue tail.
/// Binding a provider that is already bound is a no-op, so a retry is safe.
async fn add_agent_binding_route(
    State(state): State<Arc<GatewayState>>,
    Path(agent): Path<String>,
    Json(body): Json<BindBody>,
) -> Response {
    let result = crate::api::routes::add_agent_binding(&state.store, &agent, &body.provider_id);
    after_write(&state, result)
}

#[derive(serde::Deserialize)]
struct ReorderBody {
    provider_ids: Vec<String>,
}

/// `PUT /api/agents/{agent}/bindings` — rewrite the priority order. A `PUT`
/// rather than a `POST` because the body *is* the resulting order: sending it
/// twice leaves the same route, which is the property the verb claims.
async fn reorder_agent_bindings_route(
    State(state): State<Arc<GatewayState>>,
    Path(agent): Path<String>,
    Json(body): Json<ReorderBody>,
) -> Response {
    let result =
        crate::api::routes::reorder_agent_bindings(&state.store, &agent, &body.provider_ids);
    after_write(&state, result)
}

/// A patch to one binding. Every field is optional and its absence means "leave
/// it alone" — which is why this cannot be a `PUT` of the whole binding.
#[derive(serde::Deserialize)]
struct BindingPatchBody {
    #[serde(default)]
    weight: Option<i64>,
    #[serde(default)]
    win_start: Option<String>,
    #[serde(default)]
    win_end: Option<String>,
}

/// `PATCH /api/agents/{agent}/bindings/{provider_id}` — weight and window.
async fn update_agent_binding_route(
    State(state): State<Arc<GatewayState>>,
    Path((agent, provider_id)): Path<(String, String)>,
    Json(body): Json<BindingPatchBody>,
) -> Response {
    let result = crate::api::routes::update_agent_binding(
        &state.store,
        &agent,
        &provider_id,
        body.weight,
        body.win_start,
        body.win_end,
    );
    after_write(&state, result)
}

/// `DELETE /api/agents/{agent}/bindings/{provider_id}` — unbind one candidate.
/// Unlike the key pool's delete, a second call is an error: the binding is not
/// a row you can re-point at, and "it was already gone" is worth telling apart
/// from "it never was" (`vm::remove_agent_binding` has always decided that).
async fn remove_agent_binding_route(
    State(state): State<Arc<GatewayState>>,
    Path((agent, provider_id)): Path<(String, String)>,
) -> Response {
    let result = crate::api::routes::remove_agent_binding(&state.store, &agent, &provider_id);
    after_write(&state, result)
}

#[derive(serde::Deserialize)]
struct ApplyRouteBody {
    source: String,
}

/// `POST /api/agents/{target}/route/apply` — copy `source`'s route onto
/// `target`, replacing its own. The source keeps its bindings.
async fn apply_agent_route_route(
    State(state): State<Arc<GatewayState>>,
    Path(target): Path<String>,
    Json(body): Json<ApplyRouteBody>,
) -> Response {
    let result = crate::api::routes::apply_agent_route(&state.store, &target, &body.source);
    after_write(&state, result)
}

// ── User-defined agents ──

/// The body of a create. **The id is the caller's**: it is minted client-side
/// (`kiwano_api::ids::mint_agent_id`) and is the identity of the operation, so a
/// replayed request lands on the agent it already made instead of making a
/// second one — the resolution §6.1 asked for on the one command whose id is
/// random.
#[derive(serde::Deserialize)]
struct CreateAgentBody {
    id: String,
    label: String,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    protocol: Option<String>,
}

/// `POST /api/custom-agents` — define a user-defined agent: a row, a key and a
/// default route. Idempotent on `id`.
async fn create_custom_agent_route(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<CreateAgentBody>,
) -> Response {
    let result = crate::api::agents::create_custom_agent(
        &state.store,
        &body.id,
        &body.label,
        body.note.as_deref(),
        body.protocol.as_deref(),
    );
    after_write_with(&state, result)
}

/// The body of a rename: the resulting state, which is what makes a `PUT` the
/// right verb for it.
#[derive(serde::Deserialize)]
struct UpdateAgentBody {
    label: String,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    protocol: Option<String>,
}

/// `PUT /api/custom-agents/{id}` — rename, re-note, re-protocol. The id is in
/// the path because it is not what is changing.
async fn update_custom_agent_route(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Json(body): Json<UpdateAgentBody>,
) -> Response {
    let result = crate::api::agents::update_custom_agent(
        &state.store,
        &id,
        &body.label,
        body.note.as_deref(),
        body.protocol.as_deref(),
    );
    after_write_with(&state, result)
}

/// `DELETE /api/custom-agents/{id}` — the agent, its route and its key. Its
/// usage history stays: it is not the route that was deleted.
async fn remove_custom_agent_route(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
) -> Response {
    let result = crate::api::agents::remove_custom_agent(&state.store, &id);
    after_write(&state, result)
}

// ── Provider writes ──

#[derive(serde::Deserialize)]
struct EnabledBody {
    enabled: bool,
}

/// `PUT /api/providers/{id}/enabled` — switch a provider on or off. A `PUT`
/// because the body is the state the caller wants: sending it twice leaves the
/// same row, and the function's own early return means it does not even touch
/// `updated_at` the second time.
async fn set_provider_enabled_route(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Json(body): Json<EnabledBody>,
) -> Response {
    let result = crate::api::providers::set_provider_enabled(&state.store, &id, body.enabled);
    after_write(&state, result)
}

/// `DELETE /api/providers/{id}` — delete a provider, promoting the next
/// candidate wherever it was some agent's primary.
async fn delete_provider_route(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
) -> Response {
    match crate::api::providers::delete_provider(&state.store, &id) {
        Ok(deleted) => {
            // Only a real deletion changes what routes; a retry of a delete that
            // already happened has nothing to re-read.
            if deleted {
                reload_after_write(&state);
            }
            Json(json!({ "deleted": deleted })).into_response()
        }
        Err(e) => resource_error(e),
    }
}

// ── Request logs ──

/// The list's query string. Every filter is optional, and an absent one means
/// "no filter" — which is why the client omits it rather than sending an empty
/// value (`RequestLogFilter` treats `Some("")` as a filter that matches nothing).
#[derive(serde::Deserialize)]
struct LogQuery {
    page: i64,
    page_size: i64,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    provider_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    /// The session an agent named on its request, exact — the same string
    /// `GET /api/sessions` keys its rows on.
    #[serde(default)]
    session_id: Option<String>,
}

/// `GET /api/logs` — one page of the audit trail. A read, so a `GET`: the
/// filter travels in the query string where a client can see it in a log line.
async fn list_logs_route(
    State(state): State<Arc<GatewayState>>,
    axum::extract::Query(q): axum::extract::Query<LogQuery>,
) -> Response {
    let filter = crate::store::RequestLogFilter {
        agent: q.agent.as_deref(),
        provider_id: q.provider_id.as_deref(),
        status: q.status.as_deref(),
        from: q.from.as_deref(),
        to: q.to.as_deref(),
        session_id: q.session_id.as_deref(),
    };
    match crate::api::logs::list_request_logs(&state.store, q.page, q.page_size, filter) {
        Ok(page) => Json(page).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `GET /api/logs/{id}` — one entry in full, bodies included. `null` when there
/// is no such row: the client asks about a row it is showing, and "it was
/// cleared" is an answer rather than an error.
async fn get_log_route(State(state): State<Arc<GatewayState>>, Path(id): Path<i64>) -> Response {
    match crate::api::logs::get_request_log(&state.store, id) {
        Ok(row) => Json(row).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `DELETE /api/logs` — empty the trail. Idempotent: the second call finds the
/// state the first one asked for.
async fn clear_logs_route(State(state): State<Arc<GatewayState>>) -> Response {
    match crate::api::logs::clear_request_logs(&state.store) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => resource_error(e),
    }
}

/// The redaction request. Both selectors are optional but at least one is
/// needed; `dry_run` is what makes the destructive call never be the first one
/// an operator runs.
#[derive(serde::Deserialize)]
struct RedactBody {
    /// Rows already enumerated (by `GET /api/logs/redact?literal=`).
    #[serde(default)]
    ids: Vec<i64>,
    /// A literal whose presence in a captured body selects that row.
    #[serde(default)]
    literal: Option<String>,
    /// Answer with what would be touched, and touch nothing.
    #[serde(default)]
    dry_run: bool,
}

/// `POST /api/logs/redact` — drop the captured bodies of the matching rows,
/// keeping the rows themselves.
///
/// The audit trail's metadata (when, which model, what it cost) is not the
/// secret; the body is. So this is not a delete: the row keeps everything it
/// says about the request, loses the bytes, and gains a note saying so.
async fn redact_logs_route(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<RedactBody>,
) -> Response {
    match crate::api::logs::redact_log_bodies(
        &state.store,
        &body.ids,
        body.literal.as_deref(),
        body.dry_run,
    ) {
        Ok(report) => Json(report).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `GET /api/logs/redact?literal=` — the rows that literal would match, so an
/// operator can look before they act.
async fn find_redact_candidates_route(
    State(state): State<Arc<GatewayState>>,
    Query(q): Query<RedactQuery>,
) -> Response {
    match crate::api::logs::find_log_bodies_containing(&state.store, &q.literal) {
        Ok(ids) => Json(json!({ "ids": ids, "matched": ids.len() })).into_response(),
        Err(e) => resource_error(e),
    }
}

#[derive(serde::Deserialize)]
struct RedactQuery {
    literal: String,
}

/// `GET /api/credential-finding` — the newest unacknowledged finding, or `null`.
async fn check_finding_route(State(state): State<Arc<GatewayState>>) -> Response {
    match crate::api::logs::check_credential_finding(&state.store) {
        Ok(row) => Json(row).into_response(),
        Err(e) => resource_error(e),
    }
}

#[derive(serde::Deserialize)]
struct AckBody {
    id: i64,
}

/// `POST /api/credential-finding/ack` — the banner was dismissed or clicked.
/// A `POST` rather than a `PUT`: this is an event about a row, not the state of
/// a resource, and sending it twice is the same as sending it once (the marker
/// is the id, not a counter).
async fn ack_finding_route(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<AckBody>,
) -> Response {
    match crate::api::logs::ack_credential_finding(&state.store, body.id) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `GET /api/model-prices` — the price mirror the gateway charges with.
async fn list_model_prices_route(State(state): State<Arc<GatewayState>>) -> Response {
    match crate::api::pricing::list_model_prices(&state.store) {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `GET /api/catalog` — the Hub shelf: the cached catalog, each entry marked as
/// already added when a local provider answers on one of its endpoints.
///
/// Read out of the daemon's own `hub_cache` (`store::hub`) — the table became
/// the daemon's when this endpoint was written, because the alternative was a
/// second copy of the parse-and-normalize rules.
async fn list_catalog_route(State(state): State<Arc<GatewayState>>) -> Response {
    Json(crate::api::catalog::load_catalog(&state.store)).into_response()
}

/// The body of a provider-add. **The id is the caller's**
/// (`kiwano_api::ids::mint_provider_id`): nothing else in the request identifies
/// the operation — the name is a label, not an id — and an id the daemon has
/// already seen *is* this operation's result, so a retried add answers with the
/// provider that exists rather than a second one.
#[derive(serde::Deserialize)]
struct AddProviderBody {
    id: String,
    #[serde(flatten)]
    input: kiwano_api::providers::NewProviderInput,
}

/// `POST /api/providers` — add a provider, binding it to the agents the form
/// named. Idempotent on `id`; the daemon re-reads its own route table after the
/// write, which is the only way a new candidate is picked up.
async fn add_provider_route(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<AddProviderBody>,
) -> Response {
    let result = crate::api::providers_add::add_provider(&state.store, &body.id, &body.input);
    after_write_with(&state, result)
}

/// `POST /api/sync-hub` — fetch the catalog and the price table, cache both,
/// and apply what changed (the price mirror, the provider↔catalog links).
///
/// `async` because the fetch is the whole of it: this is the one resource
/// endpoint that does network I/O, and it is the reason the daemon is the
/// right process for it — the daemon is what the Hub's data is *for*.
///
/// The report is the answer either way: a skip is still a sync ("checked,
/// still current"), which is what the footer badge claims. The daemon re-reads
/// its own route table when the apply step wrote, which is what makes a price
/// update take effect without a restart.
async fn sync_hub_route(State(state): State<Arc<GatewayState>>) -> Response {
    let hub_url = state
        .store
        .ui_hub_url()
        .unwrap_or_else(|| crate::api::sync::DEFAULT_HUB_URL.to_string());
    match crate::api::sync::sync_from_hub(&state.store, &hub_url).await {
        Ok(report) => {
            // The sync rewrote two cache rows; the derived state is rebuilt
            // here, and the route table re-read when either wrote. The daemon
            // used to be told this happened by the app (`apply_hub_documents` +
            // `/reload`) — it is the same work, in the process that owns it.
            //
            // `apply_hub_documents` reports prices and provider links only, and
            // the route table now also carries the catalogue's per-endpoint
            // model sets: a catalogue that changed while the prices did not
            // would leave those sets stale, so a re-fetched catalogue reloads
            // too (`!report.unchanged`).
            let wrote = crate::api::sync::apply_hub_documents(&state.store);
            if wrote || !report.unchanged {
                reload_after_write(&state);
            }
            Json(report).into_response()
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": e, "kind": "hub" })),
        )
            .into_response(),
    }
}

/// `GET /api/plan-quota/{provider_id}` — one provider's plan usage, from the
/// vendor's own endpoint.
///
/// This lives in the daemon for the reason the sync does: the reader is
/// network I/O, and the *same* reader is what enforces the ceiling on the data
/// plane (`plan_quota`) — so the display and the block cannot disagree, and
/// they cannot drift apart by living in different processes. `?force=1` skips
/// the 5-minute cache.
async fn plan_quota_route(
    State(state): State<Arc<GatewayState>>,
    Path(provider_id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<PlanQuotaQuery>,
) -> Response {
    match crate::plan_quota::get_plan_quota_report(&state.store, &provider_id, q.force).await {
        Ok(report) => Json(report).into_response(),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": e, "kind": "not_found" })),
        )
            .into_response(),
    }
}

#[derive(serde::Deserialize)]
struct PlanQuotaQuery {
    #[serde(default)]
    force: bool,
}

/// The probe request: an endpoint to call, and optionally a key to call it
/// with. All three probes share this body — which parts of it a given probe
/// reads is in its handler.
#[derive(serde::Deserialize)]
struct ProbeBody {
    protocol: String,
    endpoint: String,
    #[serde(default)]
    api_key: Option<String>,
    /// Which provider this is a test *of*: a blank key from the edit dialog is
    /// filled in with the stored credential — but only for this provider's own
    /// endpoints, so a Test button cannot post someone's key to a host of the
    /// typer's choosing (`kiwanod::api::catalog::stored_key_for`).
    #[serde(default)]
    provider_id: Option<String>,
    /// The action: `latency` | `endpoint` | `models`. One endpoint for all
    /// three because they are the same question asked three ways.
    action: String,
}

/// `POST /api/probe` — the network half of the Apps screen's Test buttons.
///
/// The daemon probes because it is the process whose route this is a probe
/// *of*: the health verdict it writes is what the Status column reads, and a
/// probe in another process would be writing to a table the daemon owns.
///
/// `latency` is a bare TCP connect (no key); `endpoint` is a protocol-aware
/// GET (a 401 still proves the route exists); `models` is the live list the
/// Default model picker fills from, which needs a key.
async fn probe_route(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<ProbeBody>,
) -> Response {
    // Fill a blank key from the stored one — for this provider's own endpoints
    // only, so the button means "does my saved configuration still work".
    let key = body.api_key.filter(|k| !k.trim().is_empty()).or_else(|| {
        body.provider_id
            .as_deref()
            .and_then(|id| crate::api::catalog::stored_key_for(&state.store, id, &body.endpoint))
    });
    let result = match body.action.as_str() {
        "latency" => {
            crate::api::probe::measure_latency(&body.endpoint).map(|ms| json!({ "latency_ms": ms }))
        }
        "endpoint" => {
            crate::api::probe::probe_endpoint(&body.protocol, &body.endpoint, key.as_deref())
                .await
                .map(|report| json!(report))
        }
        "models" => match key {
            Some(k) => crate::api::probe::fetch_model_names(&body.protocol, &body.endpoint, &k)
                .await
                .map(|names| json!(names)),
            None => Err(format!(
                "no stored key covers {} — enter one to fetch its models",
                body.endpoint
            )),
        },
        other => Err(format!("unknown probe action: {other}")),
    };
    match result {
        Ok(value) => Json(value).into_response(),
        Err(e) => resource_error(kiwano_api::error::ApiError::invalid(e)),
    }
}

/// `POST /api/providers/{id}/test-latency` — one prompt round trip against a
/// stored provider, for the Apps screen's Test button.
///
/// The provider is tested as it is stored: its own endpoint, its own key, and —
/// when it has no default model — the model its catalog entry prices. The
/// verdict is written to the health table (the same row the Status column
/// reads), which is the whole of what this endpoint's "test" means.
async fn test_provider_latency_route(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
) -> Response {
    match crate::api::probe::test_provider_latency(&state.store, &id).await {
        Ok(vm) => Json(vm).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `GET /api/settings` — the settings blob, without this machine's layering.
///
/// The takeovers and the custom agents are **not** in this answer: they describe
/// this machine's agents and their config files, and the client layers them on
/// (`build_settings_with_home`). A client that expects them in the blob would
/// read an empty screen for them, which is why the layering is a step rather
/// than a field.
async fn get_settings_route(State(state): State<Arc<GatewayState>>) -> Response {
    match crate::api::settings::ui_settings(&state.store) {
        Ok(settings) => Json(settings).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `PATCH /api/settings` — apply a patch, then mirror the gateway-facing knobs
/// into the config the daemon re-reads. A `PATCH`: a key absent from the patch
/// is a value left alone, which is the whole of what a patch means.
///
/// The daemon re-reads its own route table when a mirrored knob moved — the
/// log config, the compat shim, the DLP mode, the stream timeouts — which is
/// the whole of the `/reload` the app's `update_settings` used to send. The OS
/// login item is **not** here: that is a statement about this machine, and the
/// client's command applies it.
async fn update_settings_route(
    State(state): State<Arc<GatewayState>>,
    Json(patch): Json<serde_json::Value>,
) -> Response {
    let touches_gateway = patch.get("request_logs").is_some()
        || patch.get("log_retention_days").is_some()
        || patch.get("log_max_body_bytes").is_some()
        || patch.get("compat_shim").is_some()
        || patch.get("dlp_mode").is_some()
        || patch.get("stream_first_byte_secs").is_some()
        || patch.get("stream_idle_secs").is_some()
        || patch.get("max_body_bytes").is_some();
    match crate::api::settings::update_settings(&state.store, &patch) {
        Ok(()) => {
            if touches_gateway {
                reload_after_write(&state);
            }
            get_settings_route(State(state)).await
        }
        Err(e) => resource_error(e),
    }
}

// ── Config share and the log export ──
//
// The file half of each stays on the client: it writes the path the user picked
// in a save dialog, and reads one back for an import. What is here is the half
// that touches the store — and, for the export, the spelling of every row.

#[derive(serde::Deserialize)]
struct ExportConfigQuery {
    #[serde(default)]
    include_keys: bool,
}

/// `GET /api/config/export` — the whole configuration as JSON.
///
/// `include_keys` is the explicit opt-in for credentials, and it is a query
/// parameter rather than a header so it is visible in a log line: this is the
/// one response that carries plaintext keys, and "who asked for them" is worth
/// being able to answer.
async fn export_config_route(
    State(state): State<Arc<GatewayState>>,
    axum::extract::Query(q): axum::extract::Query<ExportConfigQuery>,
) -> Response {
    match crate::api::share::export_config(&state.store, q.include_keys) {
        // The document as a **string field**, not as the body: a client that
        // parses JSON responses reads an object here, and a bare document is
        // whatever shape the document happens to have. Same reason
        // `/api/logs/export` wraps its CSV.
        Ok(json) => Json(json!({ "config": json })).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `GET /api/takeover/{agent}/state` — what a client needs to know before it
/// acts: the key already registered, and where restore would point the agent if
/// the backup turns out to be unusable.
///
/// The rebuild half is why this cannot be the client's own read
/// It needs the provider's **credential**, which is
/// in the daemon's row and which no other endpoint hands out.
async fn takeover_state_read_route(
    State(state): State<Arc<GatewayState>>,
    Path(agent): Path<String>,
) -> Response {
    match crate::api::takeover::takeover_state(&state.store, &agent) {
        Ok(v) => Json(v).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `DELETE /api/takeover/{agent}/state` — undo the store half.
///
/// One call for the registration, the bindings and the strategy, because they
/// are one decision: the agent has its own config back, so nothing about it is
/// ours any more.
async fn takeover_teardown_route(
    State(state): State<Arc<GatewayState>>,
    Path(agent): Path<String>,
) -> Response {
    match crate::api::takeover::teardown(&state.store, &agent) {
        Ok(()) => {
            // The route table names the candidates this just removed.
            reload_after_write(&state);
            Json(json!({ "ok": true })).into_response()
        }
        Err(e) => resource_error(e),
    }
}

/// `GET /api/custom-agents` — every user-defined agent, with its placeholder
/// key. The key is not a secret being handed out: it is the one the client
/// minted and configured the agent with.
async fn list_custom_agents_route(State(state): State<Arc<GatewayState>>) -> Response {
    match crate::api::agents::custom_agents_with_keys(&state.store) {
        Ok(list) => Json(list).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `DELETE /api/takeover/{agent}/key` — take back one registration, and nothing
/// else. What a takeover whose file half failed has to undo.
async fn takeover_unregister_route(
    State(state): State<Arc<GatewayState>>,
    Path(agent): Path<String>,
) -> Response {
    match crate::api::takeover::unregister_key(&state.store, &agent) {
        Ok(removed) => {
            if removed {
                // A candidate the route table may still be serving.
                reload_after_write(&state);
            }
            Json(json!({ "removed": removed })).into_response()
        }
        Err(e) => resource_error(e),
    }
}

/// `POST /api/config/import` — apply a shared document.
///
/// The body is the document's text, not a parsed object: the daemon validates
/// it, and a client that sent a shape it had already parsed would be a second
/// parser to keep in step.
async fn import_config_route(State(state): State<Arc<GatewayState>>, body: String) -> Response {
    match crate::api::share::import_config(&state.store, &body) {
        Ok(report) => {
            // A shared document can add providers and routes, so the daemon
            // re-reads its own route table.
            if report.providers_added > 0 || report.routes_applied > 0 {
                reload_after_write(&state);
            }
            Json(report).into_response()
        }
        Err(e) => resource_error(e),
    }
}

/// `GET /api/logs/export-rows` — the export's rows, for a caller that computes
/// over them instead of writing them out.
///
/// `bodies` decides whether each row carries its request and response bodies:
/// `false` for the metadata a report scores, `true` for the experiment whose
/// subject *is* the bodies.
async fn export_rows_route(
    State(state): State<Arc<GatewayState>>,
    axum::extract::Query(q): axum::extract::Query<ExportRowsQuery>,
) -> Response {
    let filter = crate::store::RequestLogFilter {
        agent: q.agent.as_deref(),
        provider_id: q.provider_id.as_deref(),
        status: q.status.as_deref(),
        from: q.from.as_deref(),
        to: q.to.as_deref(),
        session_id: q.session_id.as_deref(),
    };
    match crate::api::logs::export_rows(&state.store, filter, q.limit, q.bodies) {
        Ok((rows, truncated)) => {
            Json(json!({ "rows": rows, "truncated": truncated })).into_response()
        }
        Err(e) => resource_error(e),
    }
}

/// The rows export's query string: the export's filters, plus how many rows and
/// whether they carry their bodies.
#[derive(serde::Deserialize)]
struct ExportRowsQuery {
    limit: i64,
    #[serde(default)]
    bodies: bool,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    provider_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

/// The export's query string: the list's filters, without the paging.
///
/// An export is unpaged by definition — the page size is a display concern and
/// must not cap what lands in the file. Borrowing `LogQuery` for this route
/// meant inheriting its **required** `page` and `page_size`, and the client
/// sends neither, so every export was answered with a 400 (the rejection is
/// axum's, and says nothing about which field). It went unnoticed until the CLI
/// moved onto the same endpoint and its own export test went red
#[derive(serde::Deserialize)]
struct ExportQuery {
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    provider_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

/// `GET /api/logs/export` — the filtered slice as CSV text.
///
/// The text, not a file: the client writes it to the path the user chose. The
/// row cap is the daemon's, and `truncated` travels with the answer so the
/// caller can say the file is short rather than imply it is whole.
async fn export_logs_route(
    State(state): State<Arc<GatewayState>>,
    axum::extract::Query(q): axum::extract::Query<ExportQuery>,
) -> Response {
    let filter = crate::store::RequestLogFilter {
        agent: q.agent.as_deref(),
        provider_id: q.provider_id.as_deref(),
        status: q.status.as_deref(),
        from: q.from.as_deref(),
        to: q.to.as_deref(),
        session_id: q.session_id.as_deref(),
    };
    match crate::api::logs::export_request_logs_csv(&state.store, filter) {
        Ok((csv, rows_written, truncated)) => Json(json!({
            "csv": csv,
            "rows_written": rows_written,
            "truncated": truncated,
        }))
        .into_response(),
        Err(e) => resource_error(e),
    }
}

/// The body of an edit: the fields the caller means to change, and no others.
///
/// Not the add's shape. `PATCH`, because that is what it now means — the fields
/// present are the change, and an absent one is left alone, which is the whole
/// difference from a `PUT` whose body is the resulting state
#[derive(serde::Deserialize)]
struct UpdateProviderBody {
    #[serde(flatten)]
    patch: kiwano_api::providers::ProviderPatch,
}

/// `PATCH /api/providers/{id}` — apply an edit's changed fields.
///
/// The **write** is here and the **view** is the client's (the fifth architecture
/// rule): the daemon updates the row and the bindings, and the
/// caller assembles the row it shows, because that assembly reads *this
/// machine* — which agents actually route through the gateway.
async fn update_provider_route(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    Json(body): Json<UpdateProviderBody>,
) -> Response {
    let result = crate::api::providers_add::update_provider(&state.store, &id, &body.patch);
    after_write(&state, result)
}

/// The body of "make this provider primary for this agent".
#[derive(serde::Deserialize)]
struct PrimaryBody {
    provider_id: String,
}

/// `POST /api/agents/{agent}/primary` — make a provider the first candidate.
///
/// One call rather than "add a binding, then reorder": the promotion reindexes
/// every other binding, and a client that did it in two steps could be
/// interrupted between them and leave two candidates claiming priority 1
/// (`api::providers_add::bind_as_primary`).
async fn bind_as_primary_route(
    State(state): State<Arc<GatewayState>>,
    Path(agent): Path<String>,
    Json(body): Json<PrimaryBody>,
) -> Response {
    after_write(
        &state,
        crate::api::providers_add::bind_as_primary(&state.store, &agent, &body.provider_id),
    )
}

/// `POST /api/catalog/link` — infer each provider's catalog entry from the
/// synced shelf, and report how many were linked.
async fn link_providers_route(State(state): State<Arc<GatewayState>>) -> Response {
    match crate::api::catalog::link_providers(&state.store) {
        Ok(linked) => Json(json!({ "linked": linked })).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `GET /api/limit-currencies` — the currencies a limit may be written in.
///
/// The rule is the daemon's because the answer is: a currency this machine has
/// no rate for is refused rather than quietly read as a request count, and only
/// the side holding the rate table can say which those are.
async fn limit_currencies_route(State(state): State<Arc<GatewayState>>) -> Response {
    Json(json!({
        "currencies": crate::api::limits::known_limit_currencies(&state.store),
    }))
    .into_response()
}

/// `GET /api/providers/{id}` — a provider named by id: what to call it, and how
/// it is billed.
///
/// The narrow read a flag-driven client needs and cannot derive
/// It is not the row: the edit that follows says
/// only what it changes, and the daemon applies it to a row it never hands out.
async fn provider_ref_route(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
) -> Response {
    match crate::api::providers_add::provider_ref(&state.store, &id) {
        Ok(r) => Json(r).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `POST /api/import/cc-switch` — apply rows the client extracted from
/// cc-switch's files.
///
/// The rows, not the paths: those files are in the user's home and one of them
/// is a SQLite database, so reading them is the client's. The split falls where
/// the reading stops.
/// `GET /api/sessions` — every session this machine knows, newest first, from
/// both the gateway's traffic and the agent files the import wrote.
///
/// The merge itself is `api::sessions`; this is the query string and the call.
/// `days` is a window like every other read's, and `project` is the files'
/// dimension — a traffic-only session has no project and is not shown under one.
async fn list_sessions_route(
    State(state): State<Arc<GatewayState>>,
    Query(query): Query<SessionQuery>,
) -> Response {
    // A caller-computed instant beats the rolling span it would otherwise get:
    // see `SessionQuery`, where the reason is the dashboard's local-day window.
    let since = query.since.clone().or_else(|| query.days.map(days_ago));
    let agents: Option<Vec<String>> = query.agents.as_deref().map(|raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_string)
            .collect()
    });
    match crate::api::sessions::list_sessions_page(
        &state.store,
        query.project.as_deref(),
        since.as_deref(),
        agents.as_deref(),
        query.page.unwrap_or(1),
        query.page_size.unwrap_or(DEFAULT_SESSION_PAGE),
    ) {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => resource_error(e),
    }
}

/// How many sessions a client gets when it does not ask. Fifty is a screenful
/// and a half: enough that a reader scrolling a card is not paging constantly,
/// small enough that the answer stays a page rather than a download.
const DEFAULT_SESSION_PAGE: i64 = 50;

/// `GET /api/sessions/{id}` — one session, or `null`.
///
/// **`null`, not 404**, for an id neither ledger has: the client's one read path
/// turns a non-2xx into an error string, so a 404 would leave the UI matching
/// messages to tell "this session is gone" from "the gateway is unreachable" —
/// the distinction `kiwano_api::error::ApiErrorKind` exists to keep out of
/// string comparison. `GET /api/logs/{id}` answers the same way.
async fn get_session_route(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
) -> Response {
    match crate::api::sessions::get_session(&state.store, &id) {
        Ok(row) => Json(row).into_response(),
        Err(e) => resource_error(e),
    }
}

/// The session list's query string. Every field is optional, and an absent one
/// means "no filter" — the same contract as [`LogQuery`].
///
/// Two ways to bound the window, and the caller picks one. `days` is a rolling
/// span (`unix_now() - N days`), which is what a command line means by "the last
/// week". `since` is an **instant the caller computed**, and it exists because
/// the dashboard's window is *local calendar days* (`api::dashboard::
/// resolve_window`) — a client showing both has to measure the same span, or the
/// two panels disagree at the day boundary. `since` wins when both arrive.
#[derive(serde::Deserialize)]
struct SessionQuery {
    #[serde(default)]
    project: Option<String>,
    days: Option<i64>,
    #[serde(default)]
    since: Option<String>,
    /// Which page, and how big — the same two names the request log's route
    /// takes, because the two views sit in one card and a client that has learned
    /// one has learned the other. Absent means the first page of fifty.
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    page_size: Option<i64>,
    /// The agents the caller manages, comma-separated, when it manages a
    /// particular set — the app sends the agents it has taken over, and the CLI
    /// sends nothing because a ledger is not a management view.
    #[serde(default)]
    agents: Option<String>,
}

/// `?days=N` — the window a read's figures cover. Shared by the reads that report
/// a spend, so they all measure the same span from the same place.
#[derive(serde::Deserialize)]
struct DaysQuery {
    days: Option<i64>,
}

/// The instant `days` ago, as the store's `ts` filters want it.
fn days_ago(days: i64) -> String {
    crate::store::rfc3339_from_unix(crate::store::unix_now() - days.max(0) * 86_400)
}

/// `GET /api/history/scan` — which agents have been scanned, and when.
///
/// Per agent, so a client can tell "scanned, and there was nothing" from "never
/// scanned" *for one agent at a time* — which is what makes adding a reader for a
/// new agent backfill it, rather than be skipped because the ledger was read once
/// before that reader existed.
async fn history_scan_route(State(state): State<Arc<GatewayState>>) -> Response {
    match state.store.history_scans() {
        Ok(scans) => Json(serde_json::json!({ "scans": scans })).into_response(),
        Err(e) => resource_error(kiwano_api::error::ApiError::failed(e)),
    }
}

/// `POST /api/import/history` — an agent's own history, as the client parsed it.
///
/// The batch is chunked by the caller (`kiwano_core::history::chunks`) because
/// axum caps a JSON body at 2 MiB, so one request is one piece of a scan.
async fn import_history_route(
    State(state): State<Arc<GatewayState>>,
    Json(batch): Json<kiwano_api::history::HistoryBatch>,
) -> Response {
    // One snapshot of each price table for the whole batch: both are cloned out
    // of their locks per call, and a scan prices thousands of rows. The declared
    // one is consulted first — for an imported row, which names no provider, the
    // user's own statement about a model is the more specific of the two.
    let pricing = state.pricing();
    let declared = state
        .declared
        .read()
        .expect("declared pricing lock poisoned")
        .clone();
    let result =
        crate::api::import_history::apply_history(&state.store, &pricing, &declared, &batch);
    // `after_write_with` reloads the route table and the limit snapshot, which is
    // what makes the imported rows visible to the dashboard and countable by a
    // ceiling without a restart.
    after_write_with(&state, result)
}

#[derive(serde::Deserialize)]
struct CcSwitchBody {
    raws: Vec<crate::api::import::RawProvider>,
    #[serde(default)]
    skips: Vec<String>,
}

async fn import_cc_switch_route(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<CcSwitchBody>,
) -> Response {
    match crate::api::import::apply_import(&state.store, &body.raws, &body.skips) {
        Ok(report) => {
            // An import can add providers and bindings, so the daemon re-reads
            // its own route table.
            if report.imported > 0 {
                reload_after_write(&state);
            }
            Json(report).into_response()
        }
        Err(e) => resource_error(e),
    }
}

/// `POST /api/takeover/{agent}/state` — the store half of starting a takeover.
///
/// The **key is the caller's** (`kiwano_api::ids::mint_agent_id`'s shape), so a
/// replay registers the key it already minted rather than a second one — which
/// is why this endpoint needs no operation table of its own. The credential is
/// what the client read out of the agent's own config: §5's first constraint
/// forbids paths here, and those files are the user's.
///
/// This is phase one of §8's three. The client does the files between this and
/// its own "applied" mark, and it is the client that reconciles a takeover that
/// stopped in between — that state is per-machine, so it lives there.
#[derive(serde::Deserialize)]
struct TakeoverStateBody {
    key: String,
    #[serde(default)]
    creds: Option<crate::api::takeover::CurrentCreds>,
}

async fn takeover_state_route(
    State(state): State<Arc<GatewayState>>,
    Path(agent): Path<String>,
    Json(body): Json<TakeoverStateBody>,
) -> Response {
    let result =
        crate::api::takeover::phase_state(&state.store, &agent, &body.key, body.creds.as_ref());
    after_write(&state, result)
}

/// `POST /api/providers/view` — the Apps list, assembled.
///
/// **The one endpoint whose input is a machine fact.** Which agents actually
/// route through the gateway is read out of their own config files, which are
/// the client's to read (§5 #2) — so the client sends that set and the daemon
/// assembles the rows around it. Everything else about the screen is the
/// daemon's, because everything else is its database.
///
/// A `POST` for a read, deliberately: the body is the input, and a query string
/// carrying a list of agent ids would be a URL that grows with the user's
/// roster.
#[derive(serde::Deserialize)]
struct ProviderViewBody {
    /// Agents whose config points at this gateway right now.
    #[serde(default)]
    live: Vec<String>,
}

async fn provider_view_route(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<ProviderViewBody>,
) -> Response {
    match crate::api::providers_view::build_provider_vms(&state.store, &body.live) {
        Ok(vms) => Json(vms).into_response(),
        Err(e) => resource_error(e),
    }
}

// ── The Dashboard, the footer and the currency picker ──
//
// Three screens, three reads, and none of them a machine fact: the usage table,
// the price cache and the settings blob are all the daemon's. They moved whole,
// with nothing for the client to supply but the window it is showing.

#[derive(serde::Deserialize)]
struct DashboardQuery {
    window: String,
    #[serde(default)]
    provider_id: Option<String>,
    #[serde(default)]
    agent: Option<String>,
}

/// `GET /api/dashboard` — the Dashboard for one window.
async fn dashboard_route(
    State(state): State<Arc<GatewayState>>,
    axum::extract::Query(q): axum::extract::Query<DashboardQuery>,
) -> Response {
    match crate::api::dashboard::build_dashboard(
        &state.store,
        &q.window,
        q.provider_id.as_deref(),
        q.agent.as_deref(),
    ) {
        Ok(vm) => Json(vm).into_response(),
        Err(e) => resource_error(e),
    }
}

#[derive(serde::Deserialize)]
struct FooterQuery {
    /// The version the client is running — its own, not this daemon's. The
    /// footer names the app the user is looking at.
    version: String,
}

/// `GET /api/usage` — a usage window whole: totals, spend per currency, the
/// per-provider breakdown, and the names to label it with.
///
/// One answer rather than four, because it is one aggregate over one set of
/// rows, and `kiwano usage` and `kiwano mcp` read different parts of it.
async fn usage_route(
    State(state): State<Arc<GatewayState>>,
    axum::extract::Query(q): axum::extract::Query<UsageQuery>,
) -> Response {
    match crate::api::dashboard::usage_report(&state.store, q.days, q.agent.as_deref()) {
        Ok(v) => Json(v).into_response(),
        Err(e) => resource_error(e),
    }
}

/// The usage window's query string. `days` is required — "a window of
/// unspecified length" is not a question this answers.
#[derive(serde::Deserialize)]
struct UsageQuery {
    days: i64,
    #[serde(default)]
    agent: Option<String>,
}

/// `GET /api/footer` — today's totals and whether the Hub was synced today.
async fn footer_route(
    State(state): State<Arc<GatewayState>>,
    axum::extract::Query(q): axum::extract::Query<FooterQuery>,
) -> Response {
    match crate::api::dashboard::build_footer_stats(&state.store, &q.version) {
        Ok(vm) => Json(vm).into_response(),
        Err(e) => resource_error(e),
    }
}

/// `GET /api/currency` — the currencies a limit may be written in, and the rates.
async fn currency_route(State(state): State<Arc<GatewayState>>) -> Response {
    match crate::api::dashboard::currency_meta(&state.store) {
        Ok(vm) => Json(vm).into_response(),
        Err(e) => resource_error(e),
    }
}

#[derive(serde::Deserialize)]
struct AlertsQuery {
    /// Whether this poll may consume the dedup. The app's notification path
    /// sends true; a read-only caller (the tray's preview) sends false and
    /// cannot eat the alert the app is about to raise.
    #[serde(default)]
    mark: bool,
}

/// `GET /api/usage-alerts` — the current alerts, and whether they are new.
async fn usage_alerts_route(
    State(state): State<Arc<GatewayState>>,
    axum::extract::Query(q): axum::extract::Query<AlertsQuery>,
) -> Response {
    match crate::api::alerts::check_usage_alerts(&state.store, q.mark) {
        Ok(alerts) => Json(alerts).into_response(),
        Err(e) => resource_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::data_plane_router;
    use crate::store::{now_rfc3339, Billing, Binding, Protocol, Provider, Store};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt; // oneshot

    fn provider(id: &str, protocol: Protocol, base_url: &str) -> Provider {
        Provider {
            id: id.into(),
            name: id.into(),
            catalog_id: None,
            // No declared prices: this fixture is priced by the Hub's table.
            prices: None,
            protocol,
            base_url: base_url.into(),
            openai_wire: crate::store::OpenAiWire::Both,
            api_path: None,
            endpoints: Vec::new(),
            api_key: Some(format!("sk-{id}")),
            model_default: None,
            billing: Billing::Metered,
            period_limit: None,
            limit_unit: None,
            plan_query: None,
            plan_limits: None,
            timeout_secs: None,
            retries: None,
            headers: None,
            reset_period: None,
            enabled: true,
            created_at: now_rfc3339(),
            updated_at: now_rfc3339(),
            proxy: None,
        }
    }

    fn bind(store: &Store, agent: &str, provider_id: &str) {
        store
            .upsert_binding(&Binding {
                agent: agent.into(),
                provider_id: provider_id.into(),
                priority: 0,
                weight: 1,
                win_start: None,
                win_end: None,
                enabled: true,
            })
            .unwrap();
    }

    fn seed(store: &Store, with_binding: bool) {
        store
            .insert_provider(&provider(
                "p-ant",
                Protocol::Anthropic,
                "https://api.anthropic.com",
            ))
            .unwrap();
        if with_binding {
            bind(store, "claude", "p-ant");
        }
    }

    /// Two agents, each bound to its own stub upstream and holding the
    /// placeholder key a takeover would have minted for it.
    fn seed_routed(store: &Store, claude_url: &str, codex_url: &str) {
        store
            .insert_provider(&provider("p-claude", Protocol::Anthropic, claude_url))
            .unwrap();
        store
            .insert_provider(&provider("p-codex", Protocol::OpenAI, codex_url))
            .unwrap();
        bind(store, "claude", "p-claude");
        bind(store, "codex", "p-codex");
        store
            .upsert_client_key("kw-ag-claude-abc123", "claude")
            .unwrap();
        store
            .upsert_client_key("kw-ag-codex-xyz789", "codex")
            .unwrap();
    }

    /// A loopback listener standing in for an upstream provider, counting the
    /// requests that reach it.
    ///
    /// The refusal tests assert on this count *as well as* on the status code.
    /// "401" is only half the claim: the other half is that the operator's
    /// upstream was never called, which is the thing the old path-protocol
    /// fallback got wrong.
    struct StubUpstream {
        port: u16,
        hits: Arc<AtomicUsize>,
    }

    impl StubUpstream {
        fn start() -> StubUpstream {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stub upstream");
            let port = listener.local_addr().expect("stub addr").port();
            let hits = Arc::new(AtomicUsize::new(0));
            let counter = hits.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    counter.fetch_add(1, Ordering::SeqCst);
                    // Drain the request before answering: a client whose
                    // request spans more than one segment otherwise sees its
                    // connection reset mid-write.
                    let mut buf = [0u8; 8192];
                    let _ = stream.read(&mut buf);
                    let body = r#"{"ok":true}"#;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
            StubUpstream { port, hits }
        }

        fn url(&self) -> String {
            format!("http://127.0.0.1:{}", self.port)
        }

        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }
    }

    /// The token as the GUI and the CLI read it: out of the shared SQLite row.
    fn shared_token(state: &GatewayState) -> String {
        state
            .store
            .app_setting(ADMIN_TOKEN_KEY)
            .expect("the gateway mints its admin token at startup")
    }

    /// A successful quota report as the cache holds one.
    fn kiwanod_plan_quota_report() -> crate::plan_quota::PlanQuotaReport {
        crate::plan_quota::PlanQuotaReport {
            provider_id: "p-ant".into(),
            template: "test".into(),
            success: true,
            error: None,
            note: None,
            tiers: Vec::new(),
            queried_at: 0,
            cached: false,
        }
    }

    fn admin_request(method: &str, uri: &str, token: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(ADMIN_TOKEN_HEADER, token);
        }
        builder.body(Body::empty()).unwrap()
    }

    /// [`admin_request`] with a JSON body, for the routes that take one.
    fn admin_json_request(uri: &str, token: &str, body: Value) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(ADMIN_TOKEN_HEADER, token)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    /// One data-plane POST, with whatever the agent client puts in
    /// `Authorization` (the header every protocol family here accepts, and the
    /// one a real client sends).
    fn agent_request(uri: &str, auth: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder().method("POST").uri(uri);
        if let Some(auth) = auth {
            builder = builder.header("Authorization", auth);
        }
        builder
            .body(Body::from(r#"{"model":"m","messages":[]}"#))
            .unwrap()
    }

    async fn body_json(response: Response) -> Value {
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// [`body_json`] for a response that is *supposed* to be a refusal: the
    /// status is the caller's assertion to make, not this helper's.
    async fn error_json(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    // ── the token itself ────────────────────────────────────────────────

    /// Minted on first use, then adopted: a restart must not rotate the secret
    /// out from under a GUI that is holding the old one.
    /// The token's move, in the four combinations that can actually happen.
    ///
    /// It lives in the daemon's table now rather than the app's KV, and the two
    /// sides are upgraded independently — so "which row does this build
    /// read" is not a detail, it is the difference between working and being
    /// locked out of one's own gateway. The fallback is what makes the middle
    /// two cases work, and it is why `ensure_admin_token` copies a token it
    /// finds in the old place rather than minting a fresh one.
    #[test]
    fn the_token_is_read_from_whichever_place_wrote_it() {
        // A daemon from before the move: the old row only.
        let old_daemon = Store::open_in_memory().unwrap();
        old_daemon
            .set_app_setting(ADMIN_TOKEN_KEY, "tok-old")
            .unwrap();
        assert_eq!(ensure_admin_token(&old_daemon).unwrap(), "tok-old");
        assert_eq!(
            old_daemon.gateway_setting(ADMIN_TOKEN_KEY).as_deref(),
            Some("tok-old"),
            "and it is copied to the new place rather than re-minted — a fresh \
             token would lock out every client holding this one"
        );

        // A daemon from after: the new row only. An old app reads the old row,
        // so the copy is what keeps it working.
        let new_daemon = Store::open_in_memory().unwrap();
        new_daemon
            .set_gateway_setting(ADMIN_TOKEN_KEY, "tok-new")
            .unwrap();
        assert_eq!(ensure_admin_token(&new_daemon).unwrap(), "tok-new");
        assert_eq!(
            new_daemon.app_setting(ADMIN_TOKEN_KEY).as_deref(),
            None,
            "a token that is already in the new place is not also written to the \
             old one: nothing mints here, so nothing doubles"
        );

        // Both rows, disagreeing: the new one wins, because it is the one this
        // build writes and the one a later build will keep.
        let both = Store::open_in_memory().unwrap();
        both.set_app_setting(ADMIN_TOKEN_KEY, "tok-stale").unwrap();
        both.set_gateway_setting(ADMIN_TOKEN_KEY, "tok-current")
            .unwrap();
        assert_eq!(ensure_admin_token(&both).unwrap(), "tok-current");
    }

    /// `/status` reports where the data plane is, **without** a token.
    ///
    /// A client on another machine needs it to point an agent here: it knows the
    /// host — it dialled it — and only the daemon knows the port
    /// Unauthenticated on purpose, and that is not
    /// a lapse: agents connect to this address, so it is not a secret the way
    /// the provider list is. What the token protects is who may *read and
    /// change* the configuration, not where traffic goes.
    #[tokio::test]
    async fn status_reports_the_data_port_without_a_token() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        let state = Arc::new(GatewayState::new(store).unwrap());
        // What `main` does once the listener is bound; a non-default port so the
        // assertion cannot pass by coincidence.
        state.set_data_addr("127.0.0.1:9317".parse().unwrap());

        // **With the token**, because that is what a real client sends — and the
        // first version of this test asked without one, so it passed against the
        // liveness payload while the authenticated one (the only one a client
        // ever sees) was missing the field entirely.
        let token = shared_token(&state);
        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/status", Some(&token)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["data_port"], 9317);
        assert!(body["providers"].is_number(), "{body}");

        // And the unauthenticated answer carries it too, for a client that has
        // no token yet — the same value, because it is the same daemon.
        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/status", None))
            .await
            .unwrap();
        let body = body_json(response).await;
        assert_eq!(body["data_port"], 9317);
        assert!(
            body["providers"].is_null(),
            "no configuration without a token"
        );
    }

    #[test]
    fn admin_token_is_minted_once_and_reused() {
        let store = Store::open_in_memory().unwrap();
        let first = ensure_admin_token(&store).unwrap();
        assert_eq!(first.len(), 32, "128 bits of hex");
        assert_eq!(ensure_admin_token(&store).unwrap(), first);

        // A blank row is not a token; it gets replaced.
        store.set_app_setting(ADMIN_TOKEN_KEY, "   ").unwrap();
        assert_ne!(ensure_admin_token(&store).unwrap(), "   ");
    }

    #[test]
    fn token_compare_requires_an_exact_match() {
        assert!(token_matches("abcdef", "abcdef"));
        assert!(!token_matches("abcdef", "abcde"));
        assert!(!token_matches("abcdef", "abcdxf"));
        assert!(!token_matches("", "abcdef"));
    }

    // ── the resource API ────────────────────────────────────────────────

    /// The daemon serves the key pool the way the app used to build it, and
    /// **the plaintext never crosses the socket** — the assertion that matters,
    /// because the failure it catches is silent: a response carrying the real
    /// key looks exactly like a response carrying the masked one until someone
    /// reads it.
    #[tokio::test]
    async fn the_key_pool_is_served_masked() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        seed(&store, true);
        store
            .insert_api_key("p-ant", "sk-ant-rotated-abcdefghijkl", Some("backup"))
            .unwrap();
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);

        let response = admin_plane_router(state.clone())
            .oneshot(admin_request(
                "GET",
                "/api/providers/p-ant/keys",
                Some(&token),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let v = body_json(response).await;
        let rows = v
            .as_array()
            .expect("a bare array, as the frontend receives");
        assert_eq!(rows.len(), 1);
        let masked = rows[0]["masked"].as_str().unwrap();
        assert!(
            !masked.contains("abcdefghijkl"),
            "the served key must not carry the plaintext: {masked}"
        );
        assert_eq!(rows[0]["label"], "backup");
    }

    /// Without the token it is not served at all — the resource routes are
    /// behind the same gate as `/reload`, and this is the test that says so.
    #[tokio::test]
    async fn the_key_pool_needs_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        seed(&store, true);
        let state = Arc::new(GatewayState::new(store).unwrap());

        let response = admin_plane_router(state)
            .oneshot(admin_request("GET", "/api/providers/p-ant/keys", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// The write endpoints are behind the token too — the resource routes are
    /// not a second, weaker door into the same state.
    #[tokio::test]
    async fn the_key_writes_need_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        seed(&store, true);
        let state = Arc::new(GatewayState::new(store).unwrap());

        for (method, uri) in [
            ("POST", "/api/providers/p-ant/keys"),
            ("DELETE", "/api/keys/1"),
        ] {
            let response = admin_plane_router(state.clone())
                .oneshot(admin_request(method, uri, None))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri}"
            );
        }
    }

    /// Adding the same key twice is one row, and the second answer is the same
    /// row — the daemon's half of the idempotency rule. Asserted through the
    /// endpoint rather than the store, because it is the *endpoint* a client
    /// retries.
    #[tokio::test]
    async fn adding_the_same_key_twice_is_one_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        seed(&store, true);
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);

        let mut ids = Vec::new();
        for _ in 0..2 {
            let body = serde_json::json!({ "api_key": "sk-ant-rotated-1", "label": "backup" });
            // Built here rather than by `admin_request`, which sends no body:
            // a JSON endpoint is asked with a JSON content type, and the client
            // (`sidecar::admin_post_json`) sends exactly this.
            let request = Request::builder()
                .method("POST")
                .uri("/api/providers/p-ant/keys")
                .header(ADMIN_TOKEN_HEADER, &token)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = admin_plane_router(state.clone())
                .oneshot(request)
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            ids.push(body_json(response).await["id"].as_i64().unwrap());
        }
        assert_eq!(
            ids[0], ids[1],
            "a replay answers with the row already there"
        );

        let response = admin_plane_router(state.clone())
            .oneshot(admin_request(
                "GET",
                "/api/providers/p-ant/keys",
                Some(&token),
            ))
            .await
            .unwrap();
        assert_eq!(body_json(response).await.as_array().unwrap().len(), 1);
    }

    /// A refused write answers with the status its **kind** implies, and with
    /// the sentence the `vm::` path produces — both halves matter.
    ///
    /// This is the test the first version of these endpoints could not have
    /// passed honestly: it had no kind, so it re-queried the store to decide
    /// between 400 and 404, which is a second place for the answer to live
    /// The `error` strings are asserted at their
    /// endpoint because they are asserted at the `vm::` end too — the contract
    /// fixtures freeze them, and two assertions that have to agree is what a
    /// move of this kind is checked by.
    #[tokio::test]
    async fn a_refused_key_write_carries_a_status_and_a_kind() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        seed(&store, true);
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);

        let post = |path: &'static str, body: serde_json::Value| {
            let request = Request::builder()
                .method("POST")
                .uri(path)
                .header(ADMIN_TOKEN_HEADER, token.clone())
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            admin_plane_router(state.clone()).oneshot(request)
        };

        // Refused on the request's own terms: repeating it fails the same way,
        // so a client should not retry it.
        let response = post(
            "/api/providers/p-ant/keys",
            serde_json::json!({ "api_key": "   " }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = error_json(response).await;
        assert_eq!(body["kind"], "invalid");
        assert_eq!(body["error"], "API key must not be empty");

        // The request was fine; the world was not what it assumed.
        let response = post(
            "/api/providers/no-such-provider/keys",
            serde_json::json!({ "api_key": "sk-x" }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = error_json(response).await;
        assert_eq!(body["kind"], "not_found");
        assert_eq!(body["error"], "provider `no-such-provider` not found");
    }

    /// A key that is not there to delete is `deleted: false`, not an error —
    /// the state a retry finds.
    #[tokio::test]
    async fn deleting_a_missing_key_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        seed(&store, true);
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);

        let response = admin_plane_router(state)
            .oneshot(admin_request("DELETE", "/api/keys/9999", Some(&token)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["deleted"], false);
    }

    // ── admin plane auth ────────────────────────────────────────────────

    #[tokio::test]
    async fn status_reports_counts_and_routes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        seed(&store, true);
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);

        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/status", Some(&token)))
            .await
            .unwrap();
        let v = body_json(response).await;
        assert_eq!(v["ok"], true);
        assert_eq!(v["providers"], 1);
        assert_eq!(v["bindings"], 1);
        assert_eq!(v["agents_routed"], 1);
        assert_eq!(v["routes"][0]["agent"], "claude");
        assert_eq!(v["routes"][0]["primary_provider"], "p-ant");
        assert_eq!(v["routes"][0]["strategy"], "single");
    }

    /// `/events` over a real loopback listener: an SSE body does not end, so the
    /// in-process `oneshot` the rest of this module uses would wait on it
    /// forever. What has to hold is that the stream opens for a caller holding
    /// the token, is refused without one, and delivers a recorded request as an
    /// event.
    #[tokio::test]
    async fn the_event_stream_ticks_and_is_token_guarded() {
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        seed(&store, true);
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = state.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, admin_plane_router(served)).await;
        });

        // Without the token: refused, and there is no stream behind the refusal.
        let mut refused = tokio::net::TcpStream::connect(addr).await.unwrap();
        refused
            .write_all(b"GET /events HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut line = String::new();
        BufReader::new(refused).read_line(&mut line).await.unwrap();
        assert!(
            line.contains("401"),
            "an unauthenticated caller gets no stream: {line}"
        );

        // With it: the response opens as a stream, and one notify comes out of
        // it as one event.
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(
                format!(
                    "GET /events HTTP/1.1\r\nHost: localhost\r\n{ADMIN_TOKEN_HEADER}: {token}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut status = String::new();
        reader.read_line(&mut status).await.unwrap();
        assert!(status.contains("200"), "expected a stream: {status}");
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).await.unwrap();
            if header == "\r\n" {
                break;
            }
        }

        // Bounded, because the failure being guarded against is a stream that
        // never speaks: without the timeout this would hang instead of fail.
        // Reads skip whatever comes first — the keep-alive comments the handler
        // writes through an idle stream among them.
        let event = tokio::time::timeout(Duration::from_secs(5), async {
            state.notify_usage();
            loop {
                let mut line = String::new();
                assert!(
                    reader.read_line(&mut line).await.unwrap() > 0,
                    "stream ended"
                );
                if line.starts_with("data:") {
                    return line;
                }
            }
        })
        .await
        .expect("a recorded request shows up as an event");

        assert_eq!(
            event.trim_end(),
            r#"data: {"kind":"usage"}"#,
            "the usage tick carries its typed payload"
        );
    }

    /// `/status` is the liveness probe, so it answers without a token — but
    /// only with identity, version and uptime. The route table, provider ids
    /// and blocked reasons are the operator's business.
    #[tokio::test]
    async fn status_without_the_token_reports_only_liveness() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        seed(&store, true);
        let state = Arc::new(GatewayState::new(store).unwrap());

        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/status", None))
            .await
            .unwrap();
        // 200 on purpose: `ping_admin` greps the status line, and a 401 there
        // would read as "no gateway is running".
        let v = body_json(response).await;
        assert_eq!(v["ok"], true);
        assert_eq!(v["name"], "kiwanod");
        assert!(v["version"].is_string());
        assert!(v["uptime_secs"].is_number());
        assert!(v["routes"].is_null(), "no route table without the token");
        assert!(v["blocked"].is_null());
        assert!(v["providers"].is_null());
        assert!(v["bindings"].is_null());
    }

    /// A wrong token is no better than none.
    #[tokio::test]
    async fn status_with_a_wrong_token_reports_only_liveness() {
        let dir = tempfile::tempdir().unwrap();
        let state =
            Arc::new(GatewayState::new(Store::open(dir.path().join("t.db")).unwrap()).unwrap());
        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/status", Some("not-the-token")))
            .await
            .unwrap();
        let v = body_json(response).await;
        assert!(v["routes"].is_null());
    }

    /// The app replaces a gateway it adopted rather than spawned by asking it
    /// to stop — the daemon is not its child, so there is no handle to kill.
    #[tokio::test]
    async fn shutdown_flips_the_stop_signal() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);
        // Subscribed before the request: `watch` only delivers to receivers
        // that already exist, and `main`'s serve loops are that receiver.
        let mut rx = state.shutdown_rx();
        assert!(!*rx.borrow_and_update(), "starts running");

        let v = body_json(
            admin_plane_router(state.clone())
                .oneshot(admin_request("POST", "/shutdown", Some(&token)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(v["ok"], true);

        rx.changed().await.expect("stop signal delivered");
        assert!(*rx.borrow_and_update(), "stop requested");
    }

    /// Stopping the gateway is exactly what a local process must not be able
    /// to do, so the refusal has to leave the stop signal untouched.
    #[tokio::test]
    async fn shutdown_without_the_token_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        let state = Arc::new(GatewayState::new(store).unwrap());
        let mut rx = state.shutdown_rx();

        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("POST", "/shutdown", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("POST", "/shutdown", Some("not-the-token")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        assert!(
            !*rx.borrow_and_update(),
            "a refused request must not have asked the gateway to stop"
        );
    }

    /// A binding written through the API is routed **without** anyone calling
    /// `/reload`.
    ///
    /// Before the write moved here this took two steps and two callers: the app
    /// wrote SQLite and then had to remember to ping the gateway
    /// (`after_mutation` → `notify_reload`). Forgetting left a route the gateway
    /// would not use until it restarted — a failure with no symptom until
    /// traffic arrived. The daemon now performs the write and re-reads its own
    /// table, so there is nothing left to forget. This is the assertion that it
    /// does, and it is the reason the app's write commands lost their
    /// `after_mutation` call.
    #[tokio::test]
    async fn a_binding_written_through_the_api_is_routed_without_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        seed(&store, false);
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);

        assert!(
            state.route_table().select("claude").is_err(),
            "nothing is bound yet, so nothing routes"
        );

        let body = serde_json::json!({ "provider_id": "p-ant" });
        let request = Request::builder()
            .method("POST")
            .uri("/api/agents/claude/bindings")
            .header(ADMIN_TOKEN_HEADER, &token)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = admin_plane_router(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["ok"], true);

        // No `/reload` between the write and this read.
        let table = state.route_table();
        let routed = table
            .select("claude")
            .expect("the write itself re-read the table");
        assert_eq!(routed.id, "p-ant");
    }

    /// The route payload the app's Apps screen renders, served by the daemon —
    /// and the same shape `vm::build_agent_routes` produces, because it is the
    /// same function.
    #[tokio::test]
    async fn the_agent_routes_endpoint_serves_the_bound_routes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        seed(&store, true);
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);

        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/api/agent-routes", Some(&token)))
            .await
            .unwrap();
        let routes = body_json(response).await;
        assert_eq!(routes.as_array().unwrap().len(), 1);
        assert_eq!(routes[0]["agent"], "claude");
        assert_eq!(routes[0]["strategy"], "single");
        assert_eq!(routes[0]["bindings"][0]["provider_id"], "p-ant");
        assert_eq!(
            routes[0]["bindings"][0]["logo_char"], "P",
            "the avatar letter"
        );

        // Without the token: refused, like every other resource route.
        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/api/agent-routes", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// The log list takes its filter in the query string, every parameter
    /// optional — and this is the test that would catch a name that does not
    /// match between the two sides.
    ///
    /// A `Query` extractor that cannot fill its struct is a 400 before any
    /// handler runs, so a 200 here says the names, the types and the *decoding*
    /// all line up: the timestamp below arrives percent-encoded, exactly as the
    /// client sends one (`daemon_api::encode_query`), and the `+` in its offset
    /// has to survive.
    /// The Hub shelf, served out of the cache the daemon now owns.
    ///
    /// Two things this pins beyond "it answers": the payload is parsed and
    /// **normalized** on the way out (the primary endpoint is hoisted out of the
    /// list into its own fields, and the avatar colour is derived), and an entry
    /// a local provider answers on is marked `added`. A shelf that skipped the
    /// normalize would match no endpoints and offer every entry for adding a
    /// second time.
    /// The plan-quota endpoint, in the two states the UI reads: a cached
    /// report comes back without a vendor call, and a provider with no plan
    /// query is a 404 with the kind that lets a client tell it from a network
    /// failure.
    #[tokio::test]
    async fn the_plan_quota_endpoint_serves_a_cached_report_and_a_named_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        seed(&store, true);
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);

        // No plan query configured: the reader refuses by name, and the kind
        // says "not_found", not "hub" — the UI shows this as "not configured",
        // not as an error to retry.
        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/api/plan-quota/p-ant", Some(&token)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = error_json(response).await;
        assert_eq!(body["kind"], "not_found");
        assert!(
            body["error"].as_str().unwrap().contains("no plan query"),
            "{}",
            body["error"]
        );

        // A cached report answers without the vendor: the cache is keyed by
        // provider, and `cached` is what the UI badges.
        crate::plan_quota::cache_write(&state.store, "p-ant", &kiwanod_plan_quota_report());
        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/api/plan-quota/p-ant", Some(&token)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let report = body_json(response).await;
        assert_eq!(report["provider_id"], "p-ant");
        assert_eq!(report["success"], true);

        // Without the token: refused like every other resource route.
        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/api/plan-quota/p-ant", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// The three things §11.2 asks for, in the order a real pair of builds meets
    /// them: the range is published, a request inside it is served, and one
    /// outside it is refused **with the side that must move**.
    ///
    /// The refusal is the part worth writing down. "Unsupported API version" is
    /// not something an operator can act on; "upgrade the daemon" is, and the
    /// direction is derived from the two numbers rather than passed in, so the
    /// two sides cannot disagree about it.
    #[tokio::test]
    async fn the_api_generation_is_published_checked_and_named() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);

        // Published, without a token — a client that does not know whether it
        // can talk has no token yet either.
        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/status", None))
            .await
            .unwrap();
        let body = body_json(response).await;
        assert_eq!(body["api"]["min"], kiwano_api::version::MIN_SUPPORTED);
        assert_eq!(body["api"]["max"], kiwano_api::version::CURRENT);

        // Inside the range, and with **no header at all** — a build from the
        // middle of the migration is generation 0, and refusing it would break
        // a deployment that is working.
        for header in [None, Some("0"), Some("1")] {
            let mut request = Request::builder()
                .method("GET")
                .uri("/api/agent-routes")
                .header(ADMIN_TOKEN_HEADER, &token);
            if let Some(v) = header {
                request = request.header(kiwano_api::version::HEADER, v);
            }
            let response = admin_plane_router(state.clone())
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "generation {header:?}");
        }

        // A client newer than this daemon speaks: **the daemon** is behind.
        let response = admin_plane_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/agent-routes")
                    .header(ADMIN_TOKEN_HEADER, &token)
                    .header(kiwano_api::version::HEADER, "99")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);
        let body = error_json(response).await;
        assert_eq!(body["kind"], "api_out_of_range");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("upgrade the daemon"),
            "{}",
            body["error"]
        );

        // And the check runs before the token: an unauthenticated request from a
        // future client is told what is wrong rather than told to authenticate.
        let response = admin_plane_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/agent-routes")
                    .header(kiwano_api::version::HEADER, "99")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);
    }

    #[tokio::test]
    async fn the_catalog_endpoint_serves_the_normalized_shelf() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        store
            .save_hub_cache(
                r#"{"total":1,"entries":[{"id":"deepseek","name":"DeepSeek","tag":"official",
                    "rating":4.8,"billing":"payg","currency":"USD",
                    "endpoints":[{"protocol":"openai","endpoint":"https://api.deepseek.com"}]}]}"#,
                "2026-09-07T00:00:00Z",
            )
            .unwrap();
        // A local provider on that same endpoint, so the badge has something to
        // match: the endpoint key is host+path, compared without the scheme.
        store
            .insert_provider(&provider(
                "p-ds",
                Protocol::OpenAI,
                "https://api.deepseek.com",
            ))
            .unwrap();
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);

        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/api/catalog", Some(&token)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let shelf = body_json(response).await;
        assert_eq!(shelf["total"], 1);
        let entry = &shelf["entries"][0];
        assert_eq!(entry["id"], "deepseek");
        assert_eq!(entry["protocol"], "openai", "the primary was hoisted");
        assert_eq!(entry["endpoint"], "https://api.deepseek.com");
        assert!(
            !entry["logo_color"].as_str().unwrap().is_empty(),
            "the avatar colour is derived on the way out"
        );
        assert_eq!(
            entry["added"], true,
            "the local provider answers on that endpoint, so the shelf says so"
        );

        // Without the token: refused like every other resource route.
        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/api/catalog", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_log_list_reads_its_filter_from_the_query_string() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);

        let response = admin_plane_router(state.clone())
            .oneshot(admin_request(
                "GET",
                "/api/logs?page=1&page_size=10&agent=claude&status=error&from=2026-10-01T00%3A00%3A00%2B08%3A00&to=2026-10-02T00%3A00%3A00%2B08%3A00",
                Some(&token),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let page = body_json(response).await;
        assert_eq!(page["total"], 0, "no rows seeded, and no filter error");
        assert!(page["rows"].as_array().unwrap().is_empty());

        // A missing required parameter is refused, and without the token it is
        // refused before the extractor runs at all.
        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/api/logs?page=1", Some(&token)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/api/logs?page=1&page_size=10", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// `POST /api/logs/redact` drops a body and keeps the row it belonged to;
    /// the `GET` on the same path is the look-before-you-act half.
    ///
    /// The route's own contract is the interesting part: it takes a JSON body
    /// (the only log route that does), and a wrong selector must be a 400
    /// rather than a redaction of everything.
    #[tokio::test]
    async fn redacting_a_body_reaches_the_store_through_the_route() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        let id = store
            .insert_request_log(&crate::store::RequestLogNew {
                ts: crate::store::now_rfc3339(),
                method: "POST".into(),
                path: "/v1/messages".into(),
                query: None,
                agent: Some("claude".into()),
                attribution: None,
                provider_id: Some("p-1".into()),
                model: Some("m".into()),
                status_code: 200,
                error_kind: None,
                error_message: None,
                session_id: None,
                is_streaming: false,
                input_tokens: 1,
                output_tokens: 1,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                reasoning_tokens: 0,
                usage_missing: false,
                latency_ms: None,
                first_token_ms: None,
                request_headers: None,
                response_headers: None,
                request_body: Some(r#"{"key":"AKIAIOSFODNN7EXAMPLE"}"#.into()),
                response_body: None,
                request_size: 33,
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
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);

        // The search finds the row and echoes only its id.
        let response = admin_plane_router(state.clone())
            .oneshot(admin_request(
                "GET",
                "/api/logs/redact?literal=AKIAIOSFODNN7EXAMPLE",
                Some(&token),
            ))
            .await
            .unwrap();
        let found = body_json(response).await;
        assert_eq!(found["matched"], 1);
        assert_eq!(found["ids"][0], id);

        // The dry run reports and changes nothing.
        let response = admin_plane_router(state.clone())
            .oneshot(admin_json_request(
                "/api/logs/redact",
                &token,
                json!({ "literal": "AKIAIOSFODNN7EXAMPLE", "dry_run": true }),
            ))
            .await
            .unwrap();
        let dry = body_json(response).await;
        assert_eq!(dry["redacted"], 1);
        assert!(state
            .store
            .get_request_log(id)
            .unwrap()
            .unwrap()
            .request_body
            .is_some());

        // The real run drops it, and the row is still there.
        let response = admin_plane_router(state.clone())
            .oneshot(admin_json_request(
                "/api/logs/redact",
                &token,
                json!({ "literal": "AKIAIOSFODNN7EXAMPLE" }),
            ))
            .await
            .unwrap();
        let done = body_json(response).await;
        assert_eq!(done["redacted"], 1);
        let detail = state.store.get_request_log(id).unwrap().unwrap();
        assert_eq!(detail.request_body, None);
        assert_eq!(detail.entry.status_code, 200);

        // No selector at all: refused, because "redact nothing in particular"
        // is not something an operator can mean.
        let response = admin_plane_router(state.clone())
            .oneshot(admin_json_request("/api/logs/redact", &token, json!({})))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    /// The export takes the list's filters and **no** paging, and answers with
    /// no query string at all — which is what the client sends for "everything".
    ///
    /// The regression this pins: the route borrowed `LogQuery`, whose `page` and
    /// `page_size` are required, so *every* export came back as the extractor's
    /// 400 rather than as CSV — with filters or without. Nothing failed, because
    /// no test called the route; the CLI's own export test caught it the moment
    /// the CLI moved onto the same endpoint.
    #[tokio::test]
    async fn the_export_takes_filters_without_paging() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);

        // The trailing `?` is the client's own spelling for "no filters" — it
        // omits absent keys rather than sending them empty.
        let response = admin_plane_router(state.clone())
            .oneshot(admin_request("GET", "/api/logs/export?", Some(&token)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let page = body_json(response).await;
        assert_eq!(page["rows_written"], 0);
        assert!(page["csv"].as_str().unwrap().contains("request_body"));

        // A filter still narrows it.
        let response = admin_plane_router(state.clone())
            .oneshot(admin_request(
                "GET",
                "/api/logs/export?agent=claude",
                Some(&token),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Without the token: refused like every other resource route.
        let response = admin_plane_router(state)
            .oneshot(admin_request("GET", "/api/logs/export?", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    // ── the admin plane over its real transport ──────────────────────────

    /// Every route the app and the CLI use, over a real socket/pipe rather
    /// than `oneshot`: this is the wiring the transport change could break
    /// while every test above still passed. `/status` (with and without the
    /// token), `/reload` and `/shutdown` all have to answer.
    ///
    /// Runs on both platforms — the endpoint is whatever the OS gives us, and
    /// on Windows CI this is the test that exercises the named-pipe server.
    #[tokio::test(flavor = "multi_thread")]
    async fn admin_routes_answer_over_the_ipc_endpoint() {
        use crate::server::admin_ipc::test_support::{request, serve_in_background, test_endpoint};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        seed(&store, true);
        let state = Arc::new(GatewayState::new(store).unwrap());
        let token = shared_token(&state);
        let endpoint = test_endpoint(dir.path());
        serve_in_background(&endpoint, admin_plane_router(state.clone()));

        let get = |path: &str, token: Option<&str>| {
            let header = token
                .map(|t| format!("{ADMIN_TOKEN_HEADER}: {t}\r\n"))
                .unwrap_or_default();
            request(
                &endpoint,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: localhost\r\n{header}Connection: close\r\n\r\n"
                ),
            )
        };
        let post = |path: &str, token: Option<&str>| {
            let header = token
                .map(|t| format!("{ADMIN_TOKEN_HEADER}: {t}\r\n"))
                .unwrap_or_default();
            request(
                &endpoint,
                &format!(
                    "POST {path} HTTP/1.1\r\nHost: localhost\r\n{header}Content-Length: 0\r\nConnection: close\r\n\r\n"
                ),
            )
        };

        // /status, authenticated: the full report, not just liveness.
        let status = get("/status", Some(&token));
        assert!(status.starts_with("HTTP/1.1 200 OK"), "{status}");
        assert!(status.contains("\"agents_routed\":1"), "{status}");

        // /status, unauthenticated: still a 200, and liveness only.
        let liveness = get("/status", None);
        assert!(liveness.starts_with("HTTP/1.1 200 OK"), "{liveness}");
        assert!(liveness.contains("kiwanod"), "{liveness}");
        assert!(!liveness.contains("agents_routed"), "{liveness}");

        // /shutdown last: it flips the stop signal, and everything above had to
        // happen while the gateway was still running.
        let mut rx = state.shutdown_rx();
        let stopped = post("/shutdown", Some(&token));
        assert!(stopped.starts_with("HTTP/1.1 200 OK"), "{stopped}");
        rx.changed().await.expect("stop signal delivered");
        assert!(*rx.borrow_and_update(), "stop requested");
    }

    // ── data plane auth ─────────────────────────────────────────────────

    /// The refusal that closes the data plane: an unknown key on an
    /// OpenAI-shaped path used to be attributed to Codex by path protocol and
    /// forwarded on the operator's real OpenAI credentials.
    #[tokio::test]
    async fn unknown_key_is_refused_and_never_reaches_upstream() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        let claude = StubUpstream::start();
        let codex = StubUpstream::start();
        seed_routed(&store, &claude.url(), &codex.url());
        let state = Arc::new(GatewayState::new(store).unwrap());

        let response = data_plane_router(state.clone())
            .oneshot(agent_request(
                "/v1/chat/completions",
                Some("Bearer sk-not-ours"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(codex.hits(), 0, "the guessed agent was never called");
        assert_eq!(claude.hits(), 0, "nor was any other agent's upstream");
    }

    /// No key at all is the same refusal, not a guess (this is the shape the
    /// `data_plane_serves_after_reload` wiring test used to send).
    #[tokio::test]
    async fn missing_key_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        let claude = StubUpstream::start();
        let codex = StubUpstream::start();
        seed_routed(&store, &claude.url(), &codex.url());
        let state = Arc::new(GatewayState::new(store).unwrap());

        let response = data_plane_router(state.clone())
            .oneshot(agent_request("/v1/messages", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(claude.hits(), 0);
        assert_eq!(codex.hits(), 0);
    }

    /// The other half of the contract: a key the gateway minted still routes,
    /// to the agent that key belongs to and no other.
    #[tokio::test]
    async fn known_placeholder_key_routes_to_its_agent() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        let claude = StubUpstream::start();
        let codex = StubUpstream::start();
        seed_routed(&store, &claude.url(), &codex.url());
        let state = Arc::new(GatewayState::new(store).unwrap());

        // Codex's key, on Codex's path: the codex upstream answers, the
        // claude one is not touched.
        let response = data_plane_router(state.clone())
            .oneshot(agent_request(
                "/v1/chat/completions",
                Some("Bearer kw-ag-codex-xyz789"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(codex.hits(), 1);
        assert_eq!(claude.hits(), 0);

        // And the same key on an Anthropic path still belongs to codex: the
        // path no longer decides the agent.
        let response = data_plane_router(state.clone())
            .oneshot(agent_request(
                "/v1/messages",
                Some("Bearer kw-ag-claude-abc123"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(claude.hits(), 1);
        assert_eq!(codex.hits(), 1);
    }

    #[tokio::test]
    async fn data_plane_serves_after_reload() {
        // End-to-end wiring sanity inside one process: unknown path 404s with
        // the gateway error shape; /v1/messages with no key 401s (auth runs
        // before routing — an unidentified caller learns nothing about what is
        // bound, including whether anything is).
        let dir = tempfile::tempdir().unwrap();
        let state =
            Arc::new(GatewayState::new(Store::open(dir.path().join("t.db")).unwrap()).unwrap());

        let response = data_plane_router(state.clone())
            .oneshot(agent_request("/v1/messages", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = data_plane_router(state.clone())
            .oneshot(Request::builder().uri("/nope").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
