//! Gateway servers: data plane (loopback :8317) + admin plane (a unix socket or
//! a named pipe, see [`admin_ipc`]), tech.md §4.1.
//!
//! Both servers share one [`GatewayState`]: the SQLite store (SSOT) and the
//! in-memory route table that `/reload` swaps atomically.
//!
//! Only the data plane is a TCP port, and deliberately so: agents are
//! configured with a URL. The admin plane is a local IPC endpoint, which is
//! what its two clients (the app and the CLI) can use and no one else can.

pub mod admin;
pub mod admin_ipc;
pub mod data;

pub use admin::{admin_plane_router, ensure_admin_token, ADMIN_TOKEN_HEADER, ADMIN_TOKEN_KEY};
pub use admin_ipc::{
    AdminAddrError, AdminEndpoint, AdminListener, AdminStream, AdminTcp, ADMIN_ADDR_ENV,
    ADMIN_ALLOW_ANY_ENV, ADMIN_SOCKET_ENV,
};
pub use data::{data_plane_router, DataAddr, DataAddrError, DATA_ADDR_ENV, DATA_ALLOW_ANY_ENV};

use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::error::{GatewayError, Result};
use crate::router::RouteTable;
use crate::store::{
    CompatShimConfig, DlpConfig, DlpMode, LogConfig, Protocol, Store, StreamTimeouts,
};

/// The built-in max inbound body size — the default an install that configures
/// nothing gets. See [`crate::store::BodyLimitConfig`]: the cap in force is the
/// configured value, floored, or this.
///
/// The meter scans as far as the cap's *ceiling*
/// ([`crate::meter::MAX_SCAN_BYTES`]), not as far as this, so a body the gateway
/// accepted at any configured cap is always a body it can meter. This constant
/// is only the value an unconfigured install gets.
pub const DEFAULT_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Shared gateway state for both planes.
/// The data plane's conventional port, and the one a state that never serves
/// one reports. `main` overrides it with the port it actually bound.
pub const DEFAULT_DATA_PORT: u16 = 8317;

pub struct GatewayState {
    pub store: Arc<Store>,
    pub http: reqwest::Client,
    pub engine: crate::strategy::StrategyEngine,
    route_table: RwLock<Arc<RouteTable>>,
    /// Proxied transports, one per distinct proxy URL, built on first use. A
    /// provider that names a proxy must not leak that decision onto another's
    /// connection — and a proxy's own failure (a dial that never connects)
    /// must not surface as an outage on the providers that are reachable
    /// directly. Keyed by the URL rather than the provider, so two providers
    /// sharing one proxy also share its connection pool.
    proxied: std::sync::Mutex<std::collections::HashMap<String, reqwest::Client>>,
    /// Per-provider rotating cursor for multi-key round-robin
    /// (spec §4.1 P1 multi-key rotation). In-memory only; a gateway restart
    /// simply restarts each pool at its primary.
    key_cursors: std::sync::Mutex<std::collections::HashMap<String, usize>>,
    /// Session pins for the key pool: `provider \0 session` → which pool entry
    /// the conversation is on. Same reason the strategy pins a provider — the
    /// upstream prompt cache is scoped to the account a key belongs to, so a
    /// conversation that rotated mid-flight would rebuild its prefix on another
    /// account, at full price. In-memory like the cursors: a restart costs one
    /// cold prefix per live conversation, nothing more.
    key_pins: std::sync::Mutex<crate::strategy::sticky::StickyTable>,
    /// Request-log capture config, refreshed alongside the route table.
    log_cfg: RwLock<LogConfig>,
    /// Compat shim on/off, same lifecycle as `log_cfg`: read at startup,
    /// re-read on `/reload`.
    shim_cfg: RwLock<CompatShimConfig>,
    /// The credentials this install holds, for scrubbing captured bodies by
    /// value. Refreshed with the rest of the cached configuration, so a key
    /// added in the UI applies to the next request rather than the next
    /// restart — and so no request pays for a store read to be scrubbed.
    redactor: RwLock<Arc<crate::log_capture::Redactor>>,
    /// Streaming timeouts, same contract as `log_cfg`: read at startup, re-read
    /// on `/reload` so a change lands without restarting the daemon.
    stream_cfg: RwLock<StreamTimeouts>,
    /// Outbound credential detection, same contract as `log_cfg`: read at
    /// startup, re-read on `/reload`. Governance only — `Alert` adds a note to
    /// the request log and never touches the request itself.
    dlp_cfg: RwLock<DlpConfig>,
    /// How large an inbound body may be before the data plane refuses it with
    /// 413. Same lifecycle as the rest: read at startup, re-read on `/reload`.
    body_limit: RwLock<crate::store::BodyLimitConfig>,
    /// Model price table, built from the GUI-seeded `model_pricing` mirror and
    /// consulted at usage-record time to cost every metered request.
    pub(crate) pricing: RwLock<kiwano_adapters::model_pricing::PricingTable>,
    /// The prices users declared for their own providers, keyed by the local
    /// provider row id rather than by catalog entry. Asked **first** at
    /// usage-record time: these are the user's own statement about what a
    /// provider charges, and for a provider the Hub publishes nothing for they
    /// are the only statement there is.
    ///
    /// A table of its own rather than more rows in `pricing`, so the two key
    /// namespaces cannot shadow each other by string equality.
    pub(crate) declared: RwLock<kiwano_adapters::model_pricing::PricingTable>,
    /// Providers currently over a billing limit. Derived state, recomputed by
    /// `crate::limits::run`; selection reads it, so the gateway enforces limits
    /// whether or not the desktop app is open to.
    limits: RwLock<Arc<crate::limits::LimitState>>,
    pub started_at: Instant,
    pub version: &'static str,
    /// This install's identity — the same string in the database the gateway
    /// opened and in the one the app did, unless they are not the same file.
    pub install_id: String,
    /// Where the data plane listens, as a port.
    ///
    /// Reported by `/status` so a client on another machine can point an agent
    /// at it: the client knows the *host* — it
    /// dialled it — and only the daemon knows the port. The default is the
    /// conventional one, so a state built by a test that never serves a data
    /// plane still answers sensibly.
    /// The data plane's bound address. Written once by `main` after the
    /// listener is up, read by `/status` — which is how a client on another
    /// machine learns both halves of the URL it should write into an agent.
    pub data_addr: std::sync::RwLock<std::net::SocketAddr>,
    /// Optional bearer token guarding `/metrics` (KIW-PRIV-001). Set by the
    /// daemon from `KIWANO_METRICS_TOKEN`. Absent, `/metrics` stays open to any
    /// loopback caller but serves per-agent labels redacted; configured, only a
    /// caller holding the token sees the full exposition (see `crate::metrics`).
    metrics_token: Option<Arc<str>>,
    /// Flipped by the signal handler and by `POST /shutdown`. Owned here so the
    /// admin plane can request a graceful stop — the app needs that to replace
    /// a gateway left over from another version, and a daemon it adopted is not
    /// its child, so there is no handle to kill.
    shutdown: tokio::sync::watch::Sender<bool>,
    /// Events the admin plane's `/events` streams to the app. The usage tick
    /// deliberately carries no numbers: they have exactly one source (the
    /// store read the app makes after a tick), and a copy in the event would
    /// be a second truth. The *typed* events are the opposite on purpose —
    /// a DLP finding or a tripped limit is a fact that happened once, and its
    /// payload (the rule, the log id, the reason) is the one source there is.
    ///
    /// A broadcast rather than a watch: one of these is a moment, not a state,
    /// and every subscriber has to see every one of them.
    usage_ticks: tokio::sync::broadcast::Sender<GatewayEvent>,
}

/// One event on the admin plane's `/events` stream. `Usage` is the original
/// "a request was metered, re-read your numbers" tick; the rest are facts the
/// app turns into notifications and tray entries.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GatewayEvent {
    /// A request was metered — re-read the numbers. No payload, by design.
    Usage,
    /// The credential watch caught an outgoing key. `note` is the finding's
    /// own first line (rule names and counts, never the matched value);
    /// `log_id` deep-links the request-log row.
    DlpFinding {
        log_id: i64,
        agent: String,
        provider_id: Option<String>,
        note: String,
    },
    /// A provider crossed a billing limit and routing now goes around it.
    LimitHit { provider_id: String, reason: String },
    /// The inverse of [`GatewayEvent::LimitHit`]: back under the limit.
    LimitCleared { provider_id: String },
    /// A plan-quota report was **re-fetched** from the vendor, so whatever the
    /// screen shows for that provider is now out of date.
    ///
    /// Only a fresh fetch sends this: a cache hit changed nothing, and a failed
    /// query changed nothing either. Before this existed the percentage moved
    /// only when traffic happened to re-read the screen, which left an idle
    /// machine showing a stale number with no way to know.
    QuotaRefreshed { provider_id: String },
}

/// How many events a subscriber may fall behind before it is told it lagged
/// rather than given them one by one. The consumer re-reads a screen per usage
/// tick, so what it does with a backlog is the same thing either way; the
/// buffer only has to be big enough that the ordinary case never sees a gap.
const USAGE_TICK_BACKLOG: usize = 16;

/// The price table to serve from: the GUI-seeded `model_pricing` mirror, which
/// is how a Hub price refresh reaches cost recording.
///
/// There is no compiled snapshot behind it any more, so an empty mirror is
/// simply an empty table: the seeder has not run yet and requests are recorded
/// unpriced until it does. A read failure is logged rather than swallowed — it
/// now serves the same empty table as "not seeded yet", and a silent dash on
/// every cost is the hardest version of this to diagnose.
fn resolve_pricing(store: &Store) -> kiwano_adapters::model_pricing::PricingTable {
    match store.load_model_pricing() {
        Ok(rows) => kiwano_adapters::model_pricing::PricingTable::from_entries(rows),
        Err(e) => {
            tracing::warn!(error = %e, "could not read the price mirror; serving no prices");
            Default::default()
        }
    }
}

/// The declared prices to serve from: every provider row that carries them,
/// keyed by the row's own id (`Store::load_declared_prices`).
///
/// Same posture as `resolve_pricing` beside it — a read failure is logged and
/// serves an empty table rather than refusing to start. Losing declared prices
/// costs those providers their own rates (their requests fall back to the Hub's
/// table); refusing to start would cost every agent its route.
fn resolve_declared_pricing(store: &Store) -> kiwano_adapters::model_pricing::PricingTable {
    match store.load_declared_prices() {
        Ok(rows) => kiwano_adapters::model_pricing::PricingTable::from_entries(rows),
        Err(e) => {
            tracing::warn!(error = %e, "could not read the declared prices; serving none");
            Default::default()
        }
    }
}

impl GatewayState {
    /// Record the port the data plane actually bound — called by `main`, which
    /// is the only place that knows it.
    pub fn set_data_addr(&self, addr: std::net::SocketAddr) {
        if let Ok(mut slot) = self.data_addr.write() {
            *slot = addr;
        }
    }

    /// The data plane's address, as `/status` reports it.
    pub fn data_addr(&self) -> std::net::SocketAddr {
        self.data_addr
            .read()
            .map(|a| *a)
            .unwrap_or_else(|_| std::net::SocketAddr::from(([127, 0, 0, 1], DEFAULT_DATA_PORT)))
    }

    /// The transport a provider's upstream requests go over: the shared client,
    /// or one that dials through the provider's own proxy.
    ///
    /// Built lazily and cached by the proxy URL — two providers through the same
    /// proxy share one connection pool, and a provider that never asks for one
    /// never pays for it. A proxy URL the transport cannot parse is refused
    /// here, so the error names the setting rather than the first request that
    /// trips over it.
    pub fn http_for(&self, proxy: Option<&str>) -> crate::error::Result<reqwest::Client> {
        let Some(proxy) = proxy.filter(|p| !p.trim().is_empty()) else {
            return Ok(self.http.clone());
        };
        let proxy = proxy.trim();
        if let Some(client) = self
            .proxied
            .lock()
            .expect("proxied-clients lock poisoned")
            .get(proxy)
        {
            return Ok(client.clone());
        }
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(300))
            .pool_idle_timeout(Duration::from_secs(90))
            // `all`, not `https`: a provider that names one proxy means every
            // request it makes goes that way. Restricting to https would send
            // an http endpoint direct while the operator believes it is
            // proxied — a silent difference in where the credentials travel.
            .proxy(reqwest::Proxy::all(proxy).map_err(|e| {
                crate::error::GatewayError::Internal(format!("invalid proxy URL `{proxy}`: {e}"))
            })?)
            .build()?;
        self.proxied
            .lock()
            .expect("proxied-clients lock poisoned")
            .insert(proxy.to_string(), client.clone());
        Ok(client)
    }

    pub fn new(store: Store) -> Result<GatewayState> {
        let route_table = Arc::new(RouteTable::load(&store)?);
        let log_config = store.load_log_config().unwrap_or_default();
        let shim_cfg = store.load_compat_shim_config().unwrap_or_default();
        let stream_cfg = store.load_stream_timeouts().unwrap_or_default();
        let dlp_cfg = store.load_dlp_config().unwrap_or_default();
        let body_limit = store.load_body_limit_config().unwrap_or_default();
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(300))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()?;
        // Resolve before `store` moves into the Arc below. The limits are
        // seeded here so the very first request already respects them, rather
        // than being served in the window before the task's first tick.
        let redactor = crate::log_capture::Redactor::from_store(&store);
        let pricing = resolve_pricing(&store);
        let declared = resolve_declared_pricing(&store);
        let limits = crate::limits::evaluate(&store);
        // The admin plane's token, minted before either listener can bind so
        // the row the GUI reads to authenticate is on disk before the port
        // answers. A store that cannot hold it is a gateway that cannot
        // enforce anything — the same class of failure as the route table.
        admin::ensure_admin_token(&store)?;
        // This install's identity, minted beside the token and for a related
        // reason: an app that opens one database while the gateway writes to
        // another has no error and no symptom it can name. Comparing identities
        // over `/status` is how it finds out.
        let install_id = store.ensure_install_id()?;
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let (usage_ticks, _) = tokio::sync::broadcast::channel(USAGE_TICK_BACKLOG);
        Ok(GatewayState {
            store: Arc::new(store),
            http,
            engine: crate::strategy::StrategyEngine::new(),
            route_table: RwLock::new(route_table),
            proxied: std::sync::Mutex::new(std::collections::HashMap::new()),
            key_cursors: std::sync::Mutex::new(std::collections::HashMap::new()),
            key_pins: std::sync::Mutex::new(crate::strategy::sticky::StickyTable::new()),
            log_cfg: RwLock::new(log_config),
            shim_cfg: RwLock::new(shim_cfg),
            redactor: RwLock::new(Arc::new(redactor)),
            stream_cfg: RwLock::new(stream_cfg),
            dlp_cfg: RwLock::new(dlp_cfg),
            body_limit: RwLock::new(body_limit),
            pricing: RwLock::new(pricing),
            declared: RwLock::new(declared),
            limits: RwLock::new(Arc::new(limits)),
            started_at: Instant::now(),
            version: env!("CARGO_PKG_VERSION"),
            install_id,
            data_addr: std::sync::RwLock::new(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                crate::server::DEFAULT_DATA_PORT,
            ))),
            metrics_token: None,
            shutdown,
            usage_ticks,
        })
    }

    /// Opt `/metrics` into bearer-token auth (KIW-PRIV-001). Called from the
    /// daemon's startup env `KIWANO_METRICS_TOKEN`; empty or unset keeps the
    /// open-and-redacted default, so an existing Prometheus scrape keeps
    /// working without reconfiguration.
    pub fn with_metrics_token(mut self, token: Option<String>) -> Self {
        self.metrics_token = token.filter(|t| !t.is_empty()).map(Arc::from);
        self
    }

    /// A receiver the serve loops await; resolves once a stop is requested.
    /// `subscribe` rather than a stored receiver so `main` needs no plumbing.
    pub fn shutdown_rx(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// Ask both planes to stop. Idempotent — a second request is still fine,
    /// since the serve loops may not have dropped their receivers yet.
    pub fn request_shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    /// Tell `/events` subscribers that a request has just been metered.
    ///
    /// Best-effort by construction: with nobody listening the send is a no-op,
    /// and a subscriber that fell behind is told by its own `Lagged`, which the
    /// stream turns into the one tick it would have carried anyway.
    pub fn notify_usage(&self) {
        let _ = self.usage_ticks.send(GatewayEvent::Usage);
    }

    /// Publish a typed event (a DLP finding, a limit transition, a refused
    /// key). Same best-effort contract as [`Self::notify_usage`].
    pub fn notify_event(&self, event: GatewayEvent) {
        let _ = self.usage_ticks.send(event);
    }

    /// A receiver for those events — one per `/events` connection.
    pub fn usage_ticks(&self) -> tokio::sync::broadcast::Receiver<GatewayEvent> {
        self.usage_ticks.subscribe()
    }

    /// Current price-table snapshot (cheap clone; rebuilt from the mirror on
    /// `/reload`).
    pub fn pricing(&self) -> kiwano_adapters::model_pricing::PricingTable {
        self.pricing.read().expect("pricing lock poisoned").clone()
    }

    /// The providers over a limit right now (cheap `Arc` clone).
    pub fn limits(&self) -> Arc<crate::limits::LimitState> {
        self.limits.read().expect("limits lock poisoned").clone()
    }

    /// Publish a fresh evaluation, returning it. Only `crate::limits::run`
    /// writes here.
    pub fn set_limits(&self, next: crate::limits::LimitState) -> Arc<crate::limits::LimitState> {
        let next = Arc::new(next);
        *self.limits.write().expect("limits lock poisoned") = next.clone();
        next
    }

    /// Current route table snapshot (cheap `Arc` clone).
    pub fn route_table(&self) -> Arc<RouteTable> {
        self.route_table
            .read()
            .expect("route table lock poisoned")
            .clone()
    }

    /// Current request-log capture config (cheap clone).
    pub fn log_config(&self) -> LogConfig {
        self.log_cfg
            .read()
            .expect("log config lock poisoned")
            .clone()
    }

    /// Whether the compat shim sanitizes passthrough bodies (Copy, so free).
    pub fn compat_shim_enabled(&self) -> bool {
        self.shim_cfg
            .read()
            .expect("shim config lock poisoned")
            .enabled
    }

    /// The credential scrubber for captured bodies (cheap clone of an Arc).
    pub fn redactor(&self) -> Arc<crate::log_capture::Redactor> {
        self.redactor
            .read()
            .expect("redactor lock poisoned")
            .clone()
    }

    /// Current streaming timeouts (Copy, so free).
    pub fn stream_timeouts(&self) -> StreamTimeouts {
        *self.stream_cfg.read().expect("stream config lock poisoned")
    }

    /// What the credential detector does with a finding (Copy, so free).
    pub fn dlp_mode(&self) -> DlpMode {
        self.dlp_cfg.read().expect("dlp config lock poisoned").mode
    }

    /// The largest body the data plane will read right now (cheap: the config
    /// is Copy and the floor is applied on read).
    pub fn max_body_bytes(&self) -> usize {
        self.body_limit
            .read()
            .expect("body limit lock poisoned")
            .effective()
    }

    /// Next index into a provider's key pool (round-robin, spec §4.1 P1).
    /// Pools of size <= 1 always answer 0 and never touch the map.
    pub fn next_key_index(&self, provider_id: &str, pool_len: usize) -> usize {
        if pool_len <= 1 {
            return 0;
        }
        let mut cursors = self.key_cursors.lock().expect("key cursors poisoned");
        let cursor = cursors.entry(provider_id.to_string()).or_default();
        let idx = *cursor % pool_len;
        *cursor = cursor.wrapping_add(1);
        idx
    }

    /// The pool entry this session is pinned to, if the pin is still readable.
    pub fn pinned_key(
        &self,
        provider_id: &str,
        session: &str,
    ) -> Option<crate::router::PoolHandle> {
        let id = self
            .key_pins
            .lock()
            .expect("key pins poisoned")
            .get(&format!("{provider_id}\u{0}{session}"))?;
        crate::router::PoolHandle::from_pin_id(&id)
    }

    /// Pin a session to a pool entry, so its next request stays on the same
    /// upstream account.
    pub fn pin_key(&self, provider_id: &str, session: &str, handle: crate::router::PoolHandle) {
        self.key_pins
            .lock()
            .expect("key pins poisoned")
            .insert(format!("{provider_id}\u{0}{session}"), handle.pin_id());
    }

    /// Rebuild the route table from SQLite; returns the number of agents
    /// routed (used by admin `/reload`, tech.md §4.3 flow 2). The request-log
    /// config is refreshed too (best-effort — never blocks a reload).
    pub fn reload_routes(&self) -> Result<usize> {
        let table = Arc::new(RouteTable::load(&self.store)?);
        let agents = table.routes.len();
        *self.route_table.write().expect("route table lock poisoned") = table;
        if let Ok(cfg) = self.store.load_log_config() {
            *self.log_cfg.write().expect("log config lock poisoned") = cfg;
        }
        if let Ok(cfg) = self.store.load_compat_shim_config() {
            *self.shim_cfg.write().expect("shim config lock poisoned") = cfg;
        }
        // Rebuilt rather than patched, and on every reload: a provider whose key
        // the user just replaced must not be scrubbed by the old value only.
        // Bodies captured earlier keep their [REDACTED] — that is what scrubbing
        // them at capture time is for.
        *self.redactor.write().expect("redactor lock poisoned") =
            Arc::new(crate::log_capture::Redactor::from_store(&self.store));
        if let Ok(cfg) = self.store.load_stream_timeouts() {
            *self
                .stream_cfg
                .write()
                .expect("stream config lock poisoned") = cfg;
        }
        if let Ok(cfg) = self.store.load_dlp_config() {
            *self.dlp_cfg.write().expect("dlp config lock poisoned") = cfg;
        }
        if let Ok(cfg) = self.store.load_body_limit_config() {
            *self.body_limit.write().expect("body limit lock poisoned") = cfg;
        }
        // Rebuild prices too: the GUI re-seeds the mirror after a Hub refresh
        // and then reloads, which is how a price update takes effect — and this
        // is the same call the app makes after saving a provider, which is how
        // prices the user just declared start costing requests.
        *self.pricing.write().expect("pricing lock poisoned") = resolve_pricing(&self.store);
        *self
            .declared
            .write()
            .expect("declared pricing lock poisoned") = resolve_declared_pricing(&self.store);
        // And re-evaluate the ceilings: this is the call the app makes after an
        // edit, and a limit the user just typed should bind the next request
        // rather than wait up to a tick (30s) for the patrol.
        crate::limits::publish(self, crate::limits::evaluate(&self.store));
        Ok(agents)
    }
}

/// Extract the local placeholder key from inbound auth headers
/// (tech.md §4.6: `x-api-key` / `Authorization: Bearer` / `x-goog-api-key`).
/// Whether an address is one a daemon may bind without being told twice.
///
/// Shared by both planes: the admin listener (`admin_ipc`) and the data
/// listener (`main`). The *policy* is one rule — private, loopback, link-local —
/// while what each plane exposes differs, so each names its own refusal and its
/// own second switch. This used to live in `admin_ipc`, which the data plane
/// would then have had to reach into for a rule that was never about the admin
/// plane.
pub(crate) fn is_private_bind_target(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            // `is_private` is RFC1918 only, and **the tailnet range is not in
            // it**: `100.64.0.0/10` is the carrier-grade NAT block, which is
            // where Tailscale puts every device. It is the single most likely
            // address either listener is configured with, so it is checked by
            // hand rather than assumed to be covered.
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                // `fc00::/7` is every unique-local address, which is where the
                // v6 side of a tailnet lives.
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

pub fn extract_placeholder_key(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let v = v.trim();
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    if let Some(v) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if let Some(key) = v.strip_prefix("Bearer ") {
            let key = key.trim();
            if !key.is_empty() {
                return Some(key.to_string());
            }
        }
    }
    // Gemini CLI's auth header for the native Gemini API.
    if let Some(v) = headers.get("x-goog-api-key").and_then(|v| v.to_str().ok()) {
        let v = v.trim();
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    None
}

/// Build a protocol-flavored JSON error response: native shape per inbound
/// protocol family (Anthropic / OpenAI / Gemini).
pub fn error_response(
    inbound: Option<Protocol>,
    status: StatusCode,
    kind: &str,
    message: &str,
) -> Response {
    let body = match inbound {
        Some(Protocol::OpenAI) => json!({
            "error": {
                "message": message,
                "type": kind,
                "code": status.as_u16(),
            }
        }),
        // Gemini's error envelope: code/message/status, where `status` is the
        // family name the API uses (e.g. `INVALID_ARGUMENT`) — here the
        // gateway's own kind, since it is the one refusing the request.
        Some(Protocol::Gemini) => json!({
            "error": {
                "code": status.as_u16(),
                "message": message,
                "status": kind,
            }
        }),
        _ => json!({
            "type": "error",
            "error": { "type": kind, "message": message }
        }),
    };
    (status, axum::Json(body)).into_response()
}

/// Map a [`GatewayError`] onto a client-facing response.
pub fn error_into_response(err: GatewayError, inbound: Option<Protocol>) -> Response {
    // The one refusal with a clock attached: a ceiling that lifts when its
    // window rolls over can say when, and a client that knows when is a client
    // that stops retrying until then.
    let retry_after = match &err {
        GatewayError::ClientOverLimit {
            retry_after_secs, ..
        } => *retry_after_secs,
        _ => None,
    };
    let (status, kind) = match &err {
        // The data plane's inbound auth: no placeholder key, or not one of
        // ours. 401 so an agent client reports an auth problem instead of
        // retrying a request the gateway will never forward.
        GatewayError::Unauthorized(_) => (StatusCode::UNAUTHORIZED, "unauthorized"),
        GatewayError::NoBinding(_) => (StatusCode::SERVICE_UNAVAILABLE, "no_provider_bound"),
        // 429 rather than 503: the provider exists and works, the caller has
        // simply spent what it was allowed to for this period.
        GatewayError::AllOverLimit { .. } => (StatusCode::TOO_MANY_REQUESTS, "provider_over_limit"),
        // Same status as a provider ceiling and its own kind: "this agent has
        // spent what it was allowed" is a different story to tell a reader.
        GatewayError::AgentOverLimit { .. } => (StatusCode::TOO_MANY_REQUESTS, "agent_over_limit"),
        // The credential's own ceiling: 429 like the other two, and the only one
        // that can name a wait.
        GatewayError::ClientOverLimit { .. } => {
            (StatusCode::TOO_MANY_REQUESTS, "client_over_limit")
        }
        // 403, not 429, for both allowlists: retrying will never help, and a 429
        // would invite a client to back off and try the same forbidden request
        // again. The kind names which list refused.
        GatewayError::ModelNotAllowed { .. } | GatewayError::ModelUnverifiable { .. } => {
            (StatusCode::FORBIDDEN, "model_not_allowed")
        }
        GatewayError::ProviderNotAllowed { .. } => (StatusCode::FORBIDDEN, "provider_not_allowed"),
        GatewayError::ProviderNotFound(_) => (StatusCode::SERVICE_UNAVAILABLE, "provider_missing"),
        GatewayError::UnsupportedPath(_) => (StatusCode::NOT_FOUND, "unsupported_path"),
        GatewayError::Upstream(_) | GatewayError::Http(_) => {
            (StatusCode::BAD_GATEWAY, "upstream_error")
        }
        GatewayError::Store(_) | GatewayError::Internal(_) | GatewayError::Json(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
        GatewayError::Io(_) => (StatusCode::INTERNAL_SERVER_ERROR, "io_error"),
    };
    // A rejected caller is not a gateway fault, and a misconfigured agent can
    // retry this endpoint every few seconds — logging each refusal as an error
    // would bury the failures that are ours.
    if status.is_client_error() {
        tracing::warn!(error = %err, status = %status, "request refused");
    } else {
        tracing::error!(error = %err, status = %status, "request failed");
    }
    let mut response = error_response(inbound, status, kind, &err.to_string());
    if let Some(secs) = retry_after {
        // A header the protocol speaks: `Retry-After` is plain HTTP, so it
        // reaches an Anthropic, OpenAI or Gemini client all the same, and the
        // delta-seconds form needs no date arithmetic on either side.
        if let Ok(value) = axum::http::HeaderValue::from_str(&secs.to_string()) {
            response
                .headers_mut()
                .insert(axum::http::header::RETRY_AFTER, value);
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn extracts_key_from_supported_headers() {
        let mut headers = HeaderMap::new();
        assert_eq!(extract_placeholder_key(&headers), None);

        headers.insert("x-api-key", HeaderValue::from_static("kw-ag-claude-1"));
        assert_eq!(
            extract_placeholder_key(&headers).as_deref(),
            Some("kw-ag-claude-1")
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer kw-ag-codex-2"),
        );
        assert_eq!(
            extract_placeholder_key(&headers).as_deref(),
            Some("kw-ag-codex-2")
        );

        // Gemini CLI carries the placeholder key here, speaking the native
        // Gemini API.
        let mut headers = HeaderMap::new();
        headers.insert("x-goog-api-key", HeaderValue::from_static("kw-ag-gemini-3"));
        assert_eq!(
            extract_placeholder_key(&headers).as_deref(),
            Some("kw-ag-gemini-3")
        );

        // Bearer without a token or blank values are ignored.
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer "));
        assert_eq!(extract_placeholder_key(&headers), None);
    }

    // ── price table resolution ───────────────────────────────────────────

    fn entry(id: &str) -> kiwano_adapters::model_pricing::ModelPriceEntry {
        kiwano_adapters::model_pricing::ModelPriceEntry {
            long_context: None,
            provider_id: String::new(),
            off_peak: None,
            peak_hours: None,
            model_id: id.into(),
            display_name: id.into(),
            input: "1".into(),
            output: "2".into(),
            cache_read: "0".into(),
            cache_creation: "0".into(),
            cache_creation_1h: None,
            context: None,
            currency: "USD".into(),
        }
    }

    /// An unseeded mirror serves no prices. There is no compiled snapshot
    /// behind it any more, so this is also what a fresh install looks like:
    /// every request is recorded unpriced until the first sync.
    #[test]
    fn resolve_pricing_of_an_unseeded_mirror_is_empty() {
        let store = Store::open_in_memory().unwrap();
        assert!(resolve_pricing(&store)
            .find("", "claude-opus-4-8")
            .is_none());
    }

    /// A seeded mirror is served, and it is the *whole* table: the seeder
    /// always writes a complete document, so nothing is merged in behind it.
    /// This is the guard against the mirror going unread again.
    #[test]
    fn resolve_pricing_serves_the_mirror() {
        let store = Store::open_in_memory().unwrap();
        store.upsert_model_pricing(&entry("kw-test-model")).unwrap();
        let table = resolve_pricing(&store);
        assert!(
            table.find("", "kw-test-model").is_some(),
            "mirror row is served"
        );
        assert!(
            table.find("", "claude-opus-4-8").is_none(),
            "and nothing else is"
        );
    }

    /// A provider that names a proxy is routed through it; everyone else is
    /// not — which is the whole point of the setting. Proved end to end rather
    /// than by identity: `reqwest::Client` has no equality, and "a different
    /// client" would not be the property worth having anyway. The observable
    /// one is that the proxy sees the request.
    #[tokio::test]
    async fn a_proxied_provider_sends_through_its_proxy() {
        // A proxy that records what it is asked to open and answers with a bare
        // 200, whatever the method. Nothing about the request matters to this
        // test — only that it arrived here.
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        let proxy = axum::Router::new().fallback(move || {
            let c = counter.clone();
            async move {
                c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                "ok"
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, proxy).await;
        });

        let state = GatewayState::new(Store::open_in_memory().unwrap()).unwrap();

        // Through the proxy: an address that only the proxy could resolve.
        let client = state
            .http_for(Some(&format!("http://{addr}")))
            .expect("a proxy URL the transport accepts");
        let _ = client
            .get("http://upstream.invalid/v1/messages")
            .send()
            .await;
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the request went through the proxy"
        );

        // And with no proxy named, nothing is sent to it: the shared client
        // resolves the host itself and fails, which is the honest answer for an
        // address that does not exist.
        assert!(state
            .http
            .get("http://upstream.invalid/v1/messages")
            .send()
            .await
            .is_err());
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the default transport does not use the proxy"
        );

        // A URL nothing can parse is refused where it is named, rather than
        // failing on the first request that trips over it.
        assert!(state.http_for(Some("not a url")).is_err());
    }
}
