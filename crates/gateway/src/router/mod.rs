//! Route table + strategy engine (tech.md §4.7).
//!
//! The gateway keeps an in-memory [`RouteTable`] loaded from SQLite; the admin
//! plane `/reload` rebuilds it (tech.md §4.6 control channel). MVP activates
//! the `single` strategy only: each agent routes to its unique primary
//! binding. The schema already carries candidates/priorities/weights so P1
//! strategies (failover/roundrobin) slot in without another migration.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::error::{GatewayError, Result};
use crate::store::{ClientKey, OpenAiWire, Protocol, ProviderEndpoint, Store, StrategyType};

/// Canonical agent ids (tech.md §2.4 B: MVP takes over Claude Code + Codex).
pub const AGENT_CLAUDE: &str = "claude";
pub const AGENT_CODEX: &str = "codex";

/// Prefix of per-agent placeholder keys: `kw-ag-<agent>-<rand>`.
pub const PLACEHOLDER_KEY_PREFIX: &str = "kw-ag-";

/// A rotating key of a provider's pool, with the identity a session pin
/// remembers it by.
#[derive(Debug, Clone, PartialEq)]
pub struct PoolKey {
    /// The `api_keys` row id. A pin names this rather than the key's position,
    /// which a disable shifts — a pin that followed the shift would move a
    /// conversation onto another account, and with it onto a cold prompt cache.
    pub id: i64,
    pub key: String,
    /// The operator's own name for this key's account, when they gave it one.
    /// It is what the ledger records: a human reading "which account spent
    /// this" recognizes "personal" and not `#3`.
    pub label: Option<String>,
}

impl PoolKey {
    /// What this entry is called in a report or a receipt: the label, else the
    /// row id, and never the key itself.
    pub fn account_name(&self) -> String {
        match self.label.as_deref().map(str::trim) {
            Some(l) if !l.is_empty() => l.to_string(),
            _ => format!("#{}", self.id),
        }
    }
}

/// Which entry of a provider's pool a session is pinned to: the `api_keys`
/// row id for a rotating key, a fixed marker for the primary (it has no row).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolHandle {
    Primary,
    Extra(i64),
}

impl PoolHandle {
    /// The stored spelling inside the pin table.
    pub fn pin_id(self) -> String {
        match self {
            PoolHandle::Primary => "primary".to_string(),
            PoolHandle::Extra(id) => id.to_string(),
        }
    }

    /// Back from the stored spelling; anything else is no pin at all.
    pub fn from_pin_id(s: &str) -> Option<Self> {
        if s == "primary" {
            Some(PoolHandle::Primary)
        } else {
            s.parse::<i64>().ok().map(PoolHandle::Extra)
        }
    }
}

/// An upstream provider as seen by the routing/proxy layer.
#[derive(Debug, Clone, PartialEq)]
pub struct UpstreamProvider {
    pub id: String,
    pub name: String,
    /// The Hub catalog entry this provider came from (migration v12), which is
    /// the key its prices are published under. None for a hand-added provider:
    /// it is then priced at the general rate.
    pub catalog_id: Option<String>,
    pub protocol: Protocol,
    /// Which OpenAI wire this provider serves (migration v30). Carried on the
    /// route because the decision it feeds — pass through, convert, or refuse —
    /// is made per attempt, in `forward::resolve_inbound`.
    pub openai_wire: OpenAiWire,
    pub base_url: String,
    /// Optional upstream path prefix, e.g. `/anthropic` on compatible endpoints.
    pub api_path: Option<String>,
    /// Additional per-protocol endpoints (migration v7): an inbound request in
    /// one of these protocols is forwarded natively to the matching URL.
    pub endpoints: Vec<ProviderEndpoint>,
    /// Which models each protocol endpoint serves, when the Hub entry publishes
    /// it (the entry's `endpoints[].models`, built from each model's `serves`).
    ///
    /// Some vendors split their catalogue by surface — Command Code serves
    /// `claude-*` only on its Anthropic endpoint and every open model only on
    /// its OpenAI one — so "this provider has an Anthropic endpoint" does not
    /// mean "every model goes there". Empty means the entry says nothing (or
    /// this provider has no entry), and resolution keeps its protocol-only rule.
    pub endpoint_models: Vec<(Protocol, Vec<String>)>,
    pub api_key: Option<String>,
    /// Extra API keys rotating after the primary (spec §4.1 P1 multi-key rotation).
    pub extra_keys: Vec<PoolKey>,
    /// roundrobin weight (tech.md §4.7: default 1).
    pub weight: i64,
    /// timewindow local window `HH:MM` (passed through from agent_bindings).
    pub win_start: Option<String>,
    pub win_end: Option<String>,
    /// Per-provider cap on the wait for upstream response headers, seconds
    /// (migration v8; normalized: non-positive values dropped). None = the
    /// gateway defaults (10s connect / 300s read) apply.
    pub timeout_secs: Option<u64>,
    /// Same-provider re-attempts before the strategy layer moves on (v8,
    /// normalized: non-positive values dropped).
    pub retries: Option<u32>,
    /// Custom request headers merged after credential injection (v8) —
    /// `insert`-replace, so these can override the injected credentials.
    pub headers: Option<BTreeMap<String, String>>,
    /// An HTTP(S) proxy this provider sends through (migration v37); None =
    /// the gateway's default transport. Carried on the route because the
    /// transport is built per attempt, in `forward::upstream`.
    pub proxy: Option<String>,
}

/// The catalogue entry's per-endpoint model sets, as the router carries them.
///
/// The entry hoists its primary endpoint into `protocol`/`models` at load time
/// (`api::catalog::normalize_catalog_entry`), so both halves are read here: the
/// primary's pair and every extra endpoint's. An endpoint with no models is
/// left out — an empty list would read as "serves nothing", where the truth is
/// "the entry does not say", and the two must resolve differently.
fn endpoint_models(
    entry: Option<&crate::api::catalog::CatalogEntryVm>,
) -> Vec<(Protocol, Vec<String>)> {
    let Some(entry) = entry else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(protocol) = Protocol::parse_str(&entry.protocol) {
        if !entry.models.is_empty() {
            out.push((protocol, entry.models.clone()));
        }
    }
    for e in &entry.endpoints {
        if e.models.is_empty() {
            continue;
        }
        if let Some(protocol) = Protocol::parse_str(&e.protocol) {
            out.push((protocol, e.models.clone()));
        }
    }
    out
}

/// Parse the provider's stored custom-headers JSON (`{"Name":"value"}`) into
/// an ordered map. Malformed JSON degrades to None with a warning; empty
/// names/values are dropped.
fn parse_advanced_headers(raw: Option<&str>) -> Option<BTreeMap<String, String>> {
    let raw = raw?;
    match serde_json::from_str::<BTreeMap<String, String>>(raw) {
        Ok(map) => {
            let map: BTreeMap<String, String> = map
                .into_iter()
                .filter(|(k, v)| !k.trim().is_empty() && !v.is_empty())
                .collect();
            (!map.is_empty()).then_some(map)
        }
        Err(e) => {
            tracing::warn!(error = %e, "malformed provider headers JSON; ignoring");
            None
        }
    }
}

/// Routing configuration for one agent.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentRoute {
    pub agent: String,
    pub strategy: StrategyType,
    /// Raw strategy config JSON (quota thresholds etc., passed through from agent_strategies.config).
    pub config: Option<String>,
    /// Ordered candidates: priority 0 (primary) first, backups after.
    pub candidates: Vec<UpstreamProvider>,
}

/// In-memory snapshot of `providers` + `agent_strategies` + `agent_bindings`
/// + `client_keys`, rebuilt on `/reload`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RouteTable {
    /// Client key → the key row (which names its agent, and what that client may
    /// spend and use). The whole row, not just the agent, because the ceilings
    /// and allowlists are checked on the request path (limits v29).
    pub keys: HashMap<String, ClientKey>,
    /// agent → route (strategy + ordered candidates).
    pub routes: HashMap<String, AgentRoute>,
}

/// How the agent of a request was determined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attribution {
    /// A registered client key in the auth headers.
    ClientKey,
    /// Key missing/unknown → fell back by path protocol (+ warning log).
    ///
    /// No longer produced: the fallback was an open door on a loopback port
    /// (see [`route_agent`]) and is refused now. The variant stays because
    /// `request_logs.attribution` rows written before that are still rendered
    /// with it — the log UI and CSV export read the stored string.
    PathFallback,
}

/// Result of routing one inbound request.
#[derive(Debug, Clone, PartialEq)]
pub struct RoutedRequest {
    pub agent: String,
    pub attribution: Attribution,
    /// The handle of the client key that carried the request (limits v29). It
    /// rides the attempt so the metered row can name the credential that spent
    /// it — without which a key's ceiling would have nothing to count.
    pub client_key_id: String,
    /// The session the request belongs to, when it named (or implied) one. The
    /// key pool pins on it: a conversation keeps the upstream key it started
    /// on, because the prompt cache is scoped to the account behind the key.
    pub session_id: Option<String>,
    pub provider: UpstreamProvider,
}

/// One inbound request's routing decision: who it belongs to, and every
/// provider it may be served by, best first.
///
/// Separated from [`RoutedRequest`] because the two answer different questions.
/// `RoutedRequest` is one attempt's inputs — what `forward` needs. This is the
/// request's whole entitlement, and it is what lets the data plane replay a
/// failed attempt against the next candidate instead of handing the client an
/// error the gateway could have absorbed.
#[derive(Debug, Clone, PartialEq)]
pub struct RoutedPlan {
    pub agent: String,
    pub attribution: Attribution,
    /// The handle of the client key this request presented. Carried on the plan
    /// rather than re-read per attempt: every attempt of one request is the same
    /// credential, and a re-read could disagree with what was authorised.
    pub client_key_id: String,
    /// The session of the request, for the same reason: one request is one
    /// conversation whichever candidate serves it, and the key pool pins on it.
    pub session_id: Option<String>,
    /// Ordered, best first; never empty on `Ok`.
    pub candidates: Vec<UpstreamProvider>,
}

impl RoutedPlan {
    /// The attempt to make next: the best candidate still untried.
    pub fn attempt(&self, tried: usize) -> Option<RoutedRequest> {
        self.candidates.get(tried).map(|c| RoutedRequest {
            agent: self.agent.clone(),
            attribution: self.attribution,
            client_key_id: self.client_key_id.clone(),
            session_id: self.session_id.clone(),
            provider: c.clone(),
        })
    }
}

impl UpstreamProvider {
    /// Credential pool with each entry's pin identity: primary first, then
    /// extras (order preserved, duplicates of the primary dropped).
    pub fn key_pool(&self) -> Vec<(PoolHandle, &str)> {
        let mut pool: Vec<(PoolHandle, &str)> = Vec::with_capacity(1 + self.extra_keys.len());
        if let Some(k) = self.api_key.as_deref() {
            pool.push((PoolHandle::Primary, k));
        }
        for k in &self.extra_keys {
            if !pool.iter().any(|(_, s)| *s == k.key) {
                pool.push((PoolHandle::Extra(k.id), &k.key));
            }
        }
        pool
    }

    /// The additional endpoint registered for `protocol`, if any. The primary
    /// protocol/endpoint is handled before this lookup (native path).
    pub fn endpoint_for(&self, protocol: Protocol) -> Option<&ProviderEndpoint> {
        self.endpoints.iter().find(|e| e.protocol == protocol)
    }

    /// The URL a request for `protocol` goes to: the provider's own base when
    /// it is the primary protocol, else its registered endpoint for it.
    pub fn endpoint_target(&self, protocol: Protocol) -> Option<(String, Option<String>)> {
        if protocol == self.protocol {
            return Some((self.base_url.clone(), self.api_path.clone()));
        }
        self.endpoint_for(protocol)
            .map(|e| (e.base_url.clone(), e.api_path.clone()))
    }

    /// Whether the catalogue says this endpoint serves `model`. `None` when the
    /// provider publishes no sets at all — "unknown", which every caller reads
    /// as "keep the old rule" rather than as "does not serve it".
    pub fn endpoint_serves(&self, protocol: Protocol, model: &str) -> Option<bool> {
        if self.endpoint_models.is_empty() {
            return None;
        }
        Some(
            self.endpoint_models
                .iter()
                .filter(|(p, _)| *p == protocol)
                .flat_map(|(_, models)| models)
                .any(|m| m.eq_ignore_ascii_case(model)),
        )
    }
}

impl RouteTable {
    /// Rebuild the route table from the SQLite SSOT.
    pub fn load(store: &Store) -> Result<RouteTable> {
        let mut keys = HashMap::new();
        let mut agents: BTreeSet<String> = BTreeSet::new();

        for k in store.list_client_keys()? {
            agents.insert(k.agent.clone());
            keys.insert(k.key.clone(), k);
        }
        for a in store.bound_agents()? {
            agents.insert(a);
        }

        let providers: HashMap<String, _> = store
            .list_providers()?
            .into_iter()
            .map(|p| (p.id.clone(), p))
            .collect();

        // The catalogue's per-endpoint model sets, read once for the whole
        // table. A provider without a `catalog_id`, or an entry that publishes
        // no sets, simply gets an empty list — which every reader treats as
        // "unknown" and resolves the old way.
        let catalog = crate::api::catalog::catalog_snapshot(store);
        let entry_for = |catalog_id: Option<&str>| -> Option<&crate::api::catalog::CatalogEntryVm> {
            let id = catalog_id?;
            catalog.entries.iter().find(|e| e.id == id)
        };

        let mut routes = HashMap::new();
        for agent in agents {
            let strategy_row = store.get_strategy(&agent)?;
            let strategy = strategy_row
                .as_ref()
                .map(|s| s.kind)
                .unwrap_or(StrategyType::Single);
            let config = strategy_row.and_then(|s| s.config);
            let mut candidates = Vec::new();
            for b in store.bindings_for_agent(&agent)? {
                if !b.enabled {
                    continue;
                }
                match providers.get(&b.provider_id) {
                    Some(p) if p.enabled => candidates.push(UpstreamProvider {
                        id: p.id.clone(),
                        name: p.name.clone(),
                        catalog_id: p.catalog_id.clone(),
                        protocol: p.protocol,
                        openai_wire: p.openai_wire,
                        base_url: p.base_url.clone(),
                        api_path: p.api_path.clone(),
                        endpoints: p.endpoints.clone(),
                        endpoint_models: endpoint_models(entry_for(p.catalog_id.as_deref())),
                        api_key: p.api_key.clone(),
                        extra_keys: store
                            .list_api_keys(&p.id)?
                            .into_iter()
                            .filter(|k| k.enabled)
                            .map(|k| PoolKey {
                                id: k.id,
                                key: k.api_key,
                                label: k.label,
                            })
                            .collect(),
                        weight: b.weight,
                        win_start: b.win_start,
                        win_end: b.win_end,
                        timeout_secs: p.timeout_secs.filter(|&s| s > 0).map(|s| s as u64),
                        retries: p.retries.filter(|&r| r > 0).map(|r| r as u32),
                        headers: parse_advanced_headers(p.headers.as_deref()),
                        proxy: p.proxy.clone(),
                    }),
                    Some(_) => tracing::warn!(
                        agent = %agent,
                        provider_id = %b.provider_id,
                        "binding references disabled provider; skipped"
                    ),
                    None => tracing::warn!(
                        agent = %agent,
                        provider_id = %b.provider_id,
                        "binding references missing provider; skipped"
                    ),
                }
            }
            routes.insert(
                agent.clone(),
                AgentRoute {
                    agent,
                    strategy,
                    config,
                    candidates,
                },
            );
        }

        Ok(RouteTable { keys, routes })
    }

    /// The client key row a value names, if this gateway minted it.
    pub fn client_for_key(&self, key: &str) -> Option<&ClientKey> {
        self.keys.get(key)
    }

    /// Attribute a client key to its agent, if registered.
    pub fn agent_for_key(&self, key: &str) -> Option<&str> {
        self.keys.get(key).map(|k| k.agent.as_str())
    }

    /// Select the upstream provider for an agent under its strategy.
    ///
    /// Single/legacy path: always the first (primary) candidate. The live
    /// data plane uses [`resolve_via_engine`] instead; this stays for
    /// attribution-only callers and tests.
    pub fn select(&self, agent: &str) -> Result<&UpstreamProvider> {
        let route = self
            .routes
            .get(agent)
            .ok_or_else(|| GatewayError::NoBinding(agent.to_string()))?;
        route
            .candidates
            .first()
            .ok_or_else(|| GatewayError::NoBinding(agent.to_string()))
    }
}

/// The key gate alone: who this request is, or the refusal, before any bytes
/// of its body have been read.
///
/// The data plane calls this **ahead of the body read**, and the ordering is the
/// point. A gateway that buffers the whole body first and only then asks who is
/// calling will happily spend the per-request memory cap on an unauthenticated
/// caller — thirty-two megabytes of somebody's upload, times however many
/// sockets they open, since nothing here limits concurrency. The wall in front
/// of the body ([`crate::store::BodyLimitConfig`]) is a *size* wall, not a
/// *permission* wall, and putting the cheaper check first is free.
///
/// A registered key whose agent has no route is **not** refused here: that is
/// the caller's own key, and whether it can be served is a question about the
/// route table that the full resolution answers with a more specific error.
/// Only "do we know this key at all" belongs in front of the body.
pub fn authenticate_via_key<'t>(
    table: &'t RouteTable,
    placeholder_key: Option<&str>,
) -> Result<&'t ClientKey> {
    placeholder_key
        .and_then(|k| table.client_for_key(k))
        .ok_or_else(|| {
            // The key itself is never logged: an agent pointed at the wrong
            // port (or an operator pasting a real upstream key) would otherwise
            // write a live credential into the gateway log.
            tracing::warn!(
                key_present = placeholder_key.is_some(),
                "data-plane request refused: client key missing or unknown"
            );
            GatewayError::Unauthorized(if placeholder_key.is_some() {
                "unknown API key".to_string()
            } else {
                "missing API key".to_string()
            })
        })
}

/// Attribute an inbound request to its agent by client key, or refuse it.
///
/// The key is the *only* attribution source. A request that carries no key, or
/// one this gateway did not mint, is rejected here and is never forwarded —
/// this is the data plane's inbound auth, and it is deliberately unforgiving.
/// Both planes bind loopback, but loopback is not a boundary: any local
/// process can open a socket to :8317, and the path-protocol fallback that
/// used to catch an unknown key sent that request upstream **on the operator's
/// real credentials**. A wrong guess about which agent the caller is cost
/// nothing to the caller and real money to the operator.
///
/// Nothing legitimate relied on the fallback. An agent only reaches this port
/// after a takeover, and `takeover::enable` always does two things together:
/// it rewrites the agent's config to point here and injects the key it minted
/// into that same config (`kw-ag-<agent>-<rand>`, the `client_keys` row
/// this lookup reads). An agent that was never taken over talks to its real
/// upstream directly and never touches the gateway at all. The one header
/// shape to watch is a client that carries its key somewhere the gateway does
/// not read — [`crate::server::extract_placeholder_key`] covers the canonical
/// `x-api-key` / `Authorization: Bearer` / `x-goog-api-key`, which is what
/// every protocol the gateway speaks uses.
///
/// The inbound protocol is no longer consulted: it never decided *which* agent
/// to charge, only *which guess* to make when the key was unusable. Which
/// upstream speaks it is still decided downstream, in `crate::forward`.
///
/// The returned row is the whole key, not just its agent: what the client may
/// spend and which models it may name are properties of this credential, and
/// [`crate::strategy::StrategyEngine::plan`] is where they are enforced.
fn route_agent<'t>(
    table: &'t RouteTable,
    placeholder_key: Option<&str>,
) -> Result<(&'t ClientKey, &'t AgentRoute)> {
    let client = authenticate_via_key(table, placeholder_key)?;
    let route = table
        .routes
        .get(&client.agent)
        .ok_or_else(|| GatewayError::NoBinding(client.agent.clone()))?;
    Ok((client, route))
}

/// Resolve agent attribution + provider selection for one inbound request
/// via the strategy engine (tech.md §4.7: the live data-plane path).
///
/// `model` is what the client asked for, read from the body before this point
/// because a client key may allow-list models — and an allowlist has to be
/// consulted before the upstream call, not after it.
///
/// The credential's own contract is checked **here**, before the engine is
/// asked for a plan, and that is the layering: a key may be limited or scoped in
/// ways the agent is not, so it is the outer gate, and a request its own key
/// refuses never reaches the agent's budget or a provider's. Putting the checks
/// inside `plan` was the alternative; it would have threaded a credential and a
/// model through a function whose subject is strategy, and left the door open
/// for the next strategy-selection caller to forget both.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_via_engine(
    table: &RouteTable,
    engine: &crate::strategy::StrategyEngine,
    store: &crate::store::Store,
    limits: &crate::limits::LimitState,
    placeholder_key: Option<&str>,
    session: Option<&str>,
    model: Option<&str>,
) -> Result<RoutedPlan> {
    let (client, route) = route_agent(table, placeholder_key)?;
    crate::limits::check_client_key(limits, client, model)?;
    // A provider this key was not granted is not a candidate at all — pruned
    // rather than refused, so a multi-provider route can still serve the request
    // through one it may use (and `single`, which names one provider on purpose,
    // is refused instead of being promoted to a backup).
    let route = crate::limits::route_without_disallowed_providers(route, client)?;
    let candidates = engine.plan(store, &route, session, limits).await?;
    Ok(RoutedPlan {
        agent: route.agent.clone(),
        // The only attribution a routed request can have now; the variant
        // remains for historical `request_logs` rows.
        attribution: Attribution::ClientKey,
        client_key_id: client.id.clone(),
        session_id: session.map(str::to_string),
        candidates,
    })
}

/// Attribution-only resolution with single-strategy selection (kept for
/// tests and tooling; the data plane routes through the strategy engine).
pub fn resolve(table: &RouteTable, placeholder_key: Option<&str>) -> Result<RoutedRequest> {
    let (client, route) = route_agent(table, placeholder_key)?;
    let provider = table.select(&route.agent)?.clone();
    Ok(RoutedRequest {
        agent: route.agent.clone(),
        attribution: Attribution::ClientKey,
        client_key_id: client.id.clone(),
        session_id: None,
        provider,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{now_rfc3339, Billing, Binding, Provider};

    fn provider(id: &str, protocol: Protocol, enabled: bool) -> Provider {
        Provider {
            id: id.to_string(),
            name: format!("prov-{id}"),
            catalog_id: None,
            // No declared prices: this fixture is priced by the Hub's table.
            prices: None,
            protocol,
            base_url: format!("https://{id}.example.com"),
            openai_wire: OpenAiWire::Both,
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
            enabled,
            created_at: now_rfc3339(),
            updated_at: now_rfc3339(),
            proxy: None,
        }
    }

    fn binding(agent: &str, provider_id: &str, priority: i64, enabled: bool) -> Binding {
        Binding {
            agent: agent.to_string(),
            provider_id: provider_id.to_string(),
            priority,
            weight: 1,
            win_start: None,
            win_end: None,
            enabled,
        }
    }

    /// Seed a store inside a caller-owned TempDir (kept alive for the test).
    fn seeded_store(dir: &tempfile::TempDir) -> Store {
        let store = Store::open(dir.path().join("t.db")).unwrap();
        store
            .insert_provider(&provider("p-ant", Protocol::Anthropic, true))
            .unwrap();
        store
            .insert_provider(&provider("p-oai", Protocol::OpenAI, true))
            .unwrap();
        store
            .insert_provider(&provider("p-backup", Protocol::Anthropic, true))
            .unwrap();
        store
            .insert_provider(&provider("p-off", Protocol::Anthropic, false))
            .unwrap();

        store
            .upsert_strategy("claude", StrategyType::Single, None)
            .unwrap();
        store
            .upsert_strategy("codex", StrategyType::Single, None)
            .unwrap();

        store
            .upsert_binding(&binding("claude", "p-ant", 0, true))
            .unwrap();
        store
            .upsert_binding(&binding("claude", "p-backup", 1, true))
            .unwrap();
        store
            .upsert_binding(&binding("claude", "p-off", 0, true))
            .unwrap();
        store
            .upsert_binding(&binding("codex", "p-oai", 0, true))
            .unwrap();

        store
            .upsert_client_key("kw-ag-claude-abc123", AGENT_CLAUDE)
            .unwrap();
        store
            .upsert_client_key("kw-ag-codex-xyz789", AGENT_CODEX)
            .unwrap();
        store
    }

    #[test]
    fn route_table_loads_from_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = seeded_store(&dir);
        let table = RouteTable::load(&store).unwrap();

        assert_eq!(
            table.agent_for_key("kw-ag-claude-abc123"),
            Some(AGENT_CLAUDE)
        );
        assert_eq!(table.agent_for_key("kw-ag-codex-xyz789"), Some(AGENT_CODEX));
        assert_eq!(table.agent_for_key("unknown"), None);

        let claude = table.routes.get(AGENT_CLAUDE).unwrap();
        assert_eq!(claude.strategy, StrategyType::Single);
        // Priority-0 enabled candidate first; disabled p-off excluded.
        assert_eq!(claude.candidates.len(), 2);
        assert_eq!(claude.candidates[0].id, "p-ant");
        assert_eq!(claude.candidates[1].id, "p-backup");

        let codex = table.routes.get(AGENT_CODEX).unwrap();
        assert_eq!(codex.candidates.len(), 1);
        assert_eq!(codex.candidates[0].protocol, Protocol::OpenAI);
    }

    /// Additional per-protocol endpoints flow from the store into candidates
    /// (migration v7) and `endpoint_for` resolves them.
    #[test]
    fn route_table_carries_per_protocol_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let store = seeded_store(&dir);
        let mut p = provider("p-oai", Protocol::OpenAI, true);
        p.endpoints = vec![ProviderEndpoint {
            protocol: Protocol::Anthropic,
            base_url: "https://p-oai.example.com/anthropic".into(),
            api_path: None,
        }];
        store.update_provider(&p).unwrap();

        let table = RouteTable::load(&store).unwrap();
        let codex = table.routes.get(AGENT_CODEX).unwrap();
        let got = codex.candidates[0]
            .endpoint_for(Protocol::Anthropic)
            .expect("alt endpoint");
        assert_eq!(got.base_url, "https://p-oai.example.com/anthropic");
        // The provider's own protocol is not an *additional* endpoint: it is
        // the one its `protocol`/`base_url` columns already carry.
        assert!(codex.candidates[0].endpoint_for(Protocol::OpenAI).is_none());
    }

    /// Per-provider advanced forwarding settings (migration v8) flow into
    /// candidates normalized; malformed header JSON degrades to None.
    #[test]
    fn route_table_carries_advanced_settings() {
        let dir = tempfile::tempdir().unwrap();
        let store = seeded_store(&dir);
        let mut p = provider("p-ant", Protocol::Anthropic, true);
        p.timeout_secs = Some(120);
        p.retries = Some(2);
        p.headers = Some(r#"{"api-key":"azure-key","":"dropped"}"#.into());
        store.update_provider(&p).unwrap();

        let table = RouteTable::load(&store).unwrap();
        let got = &table.routes.get(AGENT_CLAUDE).unwrap().candidates[0];
        assert_eq!(got.timeout_secs, Some(120));
        assert_eq!(got.retries, Some(2));
        assert_eq!(
            got.headers
                .as_ref()
                .unwrap()
                .get("api-key")
                .map(String::as_str),
            Some("azure-key")
        );
        assert!(!got.headers.as_ref().unwrap().contains_key(""));

        // Non-positive values normalize to None (use the gateway defaults).
        let mut p = provider("p-ant", Protocol::Anthropic, true);
        p.timeout_secs = Some(0);
        p.retries = Some(-3);
        p.headers = Some("not json".into());
        store.update_provider(&p).unwrap();
        let table = RouteTable::load(&store).unwrap();
        let got = &table.routes.get(AGENT_CLAUDE).unwrap().candidates[0];
        assert_eq!(got.timeout_secs, None);
        assert_eq!(got.retries, None);
        assert_eq!(got.headers, None);
    }

    #[test]
    fn single_strategy_selects_primary() {
        let dir = tempfile::tempdir().unwrap();
        let store = seeded_store(&dir);
        let table = RouteTable::load(&store).unwrap();

        let routed = resolve(&table, Some("kw-ag-claude-abc123")).unwrap();
        assert_eq!(routed.agent, AGENT_CLAUDE);
        assert_eq!(routed.attribution, Attribution::ClientKey);
        assert_eq!(routed.provider.id, "p-ant");

        // Disabling the primary promotes the backup on the next reload.
        store
            .upsert_binding(&binding("claude", "p-ant", 0, false))
            .unwrap();
        let table = RouteTable::load(&store).unwrap();
        let routed = resolve(&table, Some("kw-ag-claude-abc123")).unwrap();
        assert_eq!(routed.provider.id, "p-backup");
    }

    /// The data plane's inbound auth: a key the gateway did not mint is
    /// refused, whatever the path protocol says the caller is. Before this,
    /// `sk-not-ours` on an OpenAI path was attributed to Codex and forwarded
    /// on the operator's own key.
    #[test]
    fn unknown_and_missing_keys_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = seeded_store(&dir);
        let table = RouteTable::load(&store).unwrap();

        // A key that is not ours, on a path that would have guessed Codex.
        let err = resolve(&table, Some("sk-not-ours")).unwrap_err();
        assert!(matches!(err, GatewayError::Unauthorized(m) if m == "unknown API key"));

        // No key at all: the same refusal, not a guess.
        let err = resolve(&table, None).unwrap_err();
        assert!(matches!(err, GatewayError::Unauthorized(m) if m == "missing API key"));

        // A real placeholder key still routes, and to its own agent.
        assert_eq!(
            resolve(&table, Some("kw-ag-codex-xyz789")).unwrap().agent,
            AGENT_CODEX
        );
    }

    #[test]
    fn select_errors_without_binding() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();

        // Key registered but agent has no bindings → a clean 503, not a 401:
        // the caller is identified, it simply has nothing to route to.
        store
            .upsert_client_key("kw-ag-codex-unbound", AGENT_CODEX)
            .unwrap();
        let table = RouteTable::load(&store).unwrap();
        let err = resolve(&table, Some("kw-ag-codex-unbound")).unwrap_err();
        assert!(matches!(err, GatewayError::NoBinding(a) if a == AGENT_CODEX));
    }

    /// The catalogue's per-endpoint model sets reach the candidate, and a
    /// provider without a catalogue entry carries none — which is what keeps
    /// every other provider on the protocol-only rule.
    #[test]
    fn route_table_carries_the_catalogues_endpoint_model_sets() {
        let dir = tempfile::tempdir().unwrap();
        let store = seeded_store(&dir);

        // The shape `catalog_snapshot` normalizes: the primary endpoint
        // hoisted into `protocol`/`models`, extras under `endpoints`.
        let payload = r#"{"total":1,"entries":[{
            "id":"commandcode","name":"Command Code",
            "protocol":"openai","endpoint":"https://api.commandcode.ai/provider/v1",
            "models":["deepseek/deepseek-v4.1-flash"],
            "endpoints":[{"protocol":"anthropic",
                          "endpoint":"https://api.commandcode.ai/provider",
                          "models":["claude-sonnet-5-5"]}],
            "tag":"aggregate","rating":3.8,"billing":"both","added":false
        }]}"#;
        store.save_hub_cache(payload, "t").unwrap();

        // p-oai already exists in the seeded store and is Codex's candidate.
        let mut p = provider("p-oai", Protocol::OpenAI, true);
        p.catalog_id = Some("commandcode".into());
        p.endpoints = vec![ProviderEndpoint {
            protocol: Protocol::Anthropic,
            base_url: "https://api.commandcode.ai/provider".into(),
            api_path: None,
        }];
        store.update_provider(&p).unwrap();

        let table = RouteTable::load(&store).unwrap();
        let cc = &table.routes.get(AGENT_CODEX).unwrap().candidates[0];
        assert_eq!(
            cc.endpoint_serves(Protocol::OpenAI, "deepseek/deepseek-v4.1-flash"),
            Some(true)
        );
        assert_eq!(
            cc.endpoint_serves(Protocol::OpenAI, "claude-sonnet-5-5"),
            Some(false)
        );
        assert_eq!(
            cc.endpoint_serves(Protocol::Anthropic, "claude-sonnet-5-5"),
            Some(true)
        );

        // A hand-added provider has no entry: `None`, not "serves nothing".
        assert_eq!(
            cc.endpoint_serves(Protocol::Anthropic, "unknown"),
            Some(false)
        );
        let other = &table.routes.get(AGENT_CLAUDE).unwrap().candidates[0];
        assert_eq!(other.endpoint_models, Vec::new());
        assert_eq!(
            other.endpoint_serves(Protocol::Anthropic, "claude-sonnet-5-5"),
            None
        );
    }
}
