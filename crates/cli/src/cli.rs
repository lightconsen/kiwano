//! The command tree.
//!
//! Globals are `global = true` so they stay position-independent: `kiwano
//! providers list --json` and `kiwano --json providers list` are the same
//! command. The hand-rolled parser accepted them anywhere and scripts in the
//! wild are written both ways, so this is a compatibility requirement rather
//! than a style choice.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "kiwano",
    version,
    about = "Manage Kiwano providers without the desktop app",
    long_about = "Manage Kiwano providers without the desktop app.\n\n\
        Talks to the gateway's admin plane — the process that owns the \
        database — so it works on a headless server, and against a daemon on \
        another machine.",
    disable_help_subcommand = true
)]
pub struct Cli {
    /// SQLite file (default ~/.kiwano/kiwano.db, env KIWANO_DB_PATH)
    #[arg(long, global = true, value_name = "PATH")]
    pub db: Option<PathBuf>,

    /// Where the gateway admin plane is: a socket file on unix, a pipe name on
    /// Windows (default: admin.sock beside the database, env KIWANO_ADMIN_SOCKET)
    #[arg(long, global = true, value_name = "TARGET")]
    pub admin_socket: Option<String>,

    /// Machine-readable output on stdout
    #[arg(long, global = true)]
    pub json: bool,

    /// Suppress informational notes
    #[arg(long, global = true)]
    pub quiet: bool,

    /// Port an agent's config is pointed at when it is taken over
    #[arg(
        long,
        global = true,
        value_name = "PORT",
        env = "KIWANO_DATA_PORT",
        default_value_t = 8317
    )]
    pub data_port: u16,

    /// Root the agent config files live under (default $HOME)
    #[arg(long, global = true, value_name = "PATH")]
    pub home: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Gateway, store and route summary (exit 1 when the gateway is down)
    Status,

    /// Providers: add, inspect, bind, delete
    #[command(subcommand)]
    Providers(ProvidersCmd),

    /// A provider's rotating API keys
    #[command(subcommand)]
    Keys(KeysCmd),

    /// The data plane's client keys: what an agent presents, what it may spend,
    /// and what it may name. (Not `keys` — that one rotates a *provider's*
    /// credentials; these are the credentials the gateway checks on the way in.)
    #[command(subcommand)]
    Clients(ClientsCmd),

    /// The agents' own history, read from their session files and imported, so a
    /// fresh install's dashboard is not empty
    #[command(subcommand)]
    History(HistoryCmd),

    /// Sessions, from both ledgers: what the gateway routed and what the agents'
    /// own files say. One row per session id, saying which side it came from.
    /// (The two sides are never added — see the docs' "which numbers come from
    /// where".)
    Sessions(SessionsArgs),

    /// Usage totals
    Usage(UsageArgs),

    /// How the agents spend their tokens: cache, context growth, retries
    Insights(InsightsArgs),

    /// MCP stdio server: let agents query their own aggregate stats.
    /// Off until enabled under Settings → Features; wire it into an agent
    /// with {"command": "kiwano", "args": ["mcp"]} in its MCP config.
    Mcp,

    /// Cache-shaping offline experiment: would body normalization lengthen
    /// the prefix adjacent turns share? Read-only (Features)
    CacheExperiment(CacheExperimentArgs),

    /// Coding agents: detect them, and route them through the gateway
    #[command(subcommand)]
    Agents(AgentsCmd),

    /// Agent routes: strategy and candidate order
    #[command(subcommand)]
    Routes(RoutesCmd),

    /// Request logs: what the gateway routed, and what it cost
    #[command(subcommand)]
    Logs(LogsCmd),

    /// Insights-derived rules in the agent's instruction file (Features)
    #[command(subcommand)]
    Rules(RulesCmd),

    /// Requests, tokens, cost and latency over a window
    Dashboard(DashboardArgs),

    /// Providers that have spent their allowance for the current period
    Alerts {
        /// Record the alert as delivered, which suppresses the desktop
        /// notification. Off by default so a poll cannot eat the user's alert.
        #[arg(long)]
        mark_notified: bool,
    },

    /// The gateway daemon
    #[command(subcommand)]
    Gateway(GatewayCmd),

    /// Gateway and UI settings
    #[command(subcommand)]
    Settings(SettingsCmd),

    /// Whole-configuration export and import (the `kiwano-config v1` format)
    #[command(subcommand)]
    Config(ConfigCmd),

    /// The provider catalog: what the shelf offers, and the Hub it syncs from
    #[command(subcommand)]
    Catalog(CatalogCmd),

    /// Migrate a configuration from cc-switch
    #[command(subcommand)]
    Import(ImportCmd),

    /// The database file itself: what it holds, and reclaiming its space
    #[command(subcommand)]
    Db(DbCmd),

    /// Update this machine's CLI and gateway to a published release
    ///
    /// The desktop app updates itself; this is the same operation for a server
    /// with no app on it. Downloads the bundle for this platform, checks it
    /// against the digest the release publishes, and replaces `kiwano` and
    /// `kiwanod` beside the running client — each atomically, so an interrupted
    /// upgrade leaves the old pair working. The gateway is *not* restarted:
    /// whether it runs under systemd or by hand is this machine's business, and
    /// the command prints the right one to run.
    Upgrade(UpgradeArgs),
}

#[derive(Debug, Args)]
pub struct UpgradeArgs {
    /// Report whether a newer release exists, and install nothing
    #[arg(long)]
    pub check: bool,

    /// Say what would be installed, and download nothing
    #[arg(long)]
    pub dry_run: bool,

    /// Install a particular release (`v0.4.19`) instead of the newest — how a
    /// bad release is rolled back
    #[arg(long, value_name = "TAG")]
    pub version: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum DbCmd {
    /// What the store holds, and what each part of it costs
    Stats,

    /// Return deleted space to the disk
    ///
    /// SQLite never shrinks a file on its own: a deleted row's pages go on a
    /// free list and are reused by later writes, so a database that once held
    /// 25 GB of captured bodies reports 25 GB forever. Compacting rewrites the
    /// file to only the pages still in use, which needs an exclusive lock — the
    /// gateway must be stopped first, or this refuses rather than waiting.
    Vacuum {
        /// Report how much would be reclaimed, without reclaiming it
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum SettingsCmd {
    /// Every setting, as stored
    Get,

    /// Change settings
    ///
    /// Values are parsed as JSON when they look like JSON, so `false`, `30` and
    /// `{"a":1}` all land as their type rather than as strings.
    Set {
        /// `key=value`, repeatable
        #[arg(long = "key", value_name = "KEY=VALUE")]
        keys: Vec<String>,

        /// A JSON object merged over the current settings
        #[arg(long, value_name = "JSON")]
        patch: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ConfigCmd {
    /// Write the whole configuration to a file
    Export {
        #[arg(long, value_name = "PATH")]
        out: PathBuf,

        /// Include provider API keys. The file is written owner-only (`0600`).
        #[arg(long)]
        include_keys: bool,
    },

    /// Merge a configuration file in (matched by name and endpoint)
    Import {
        #[arg(long, value_name = "PATH")]
        file: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
pub enum CatalogCmd {
    /// What the shelf offers
    List {
        /// official | aggregate | third | free
        #[arg(long, value_name = "TAG")]
        tag: Option<String>,

        /// Case-insensitive substring of the provider name
        #[arg(long, value_name = "QUERY")]
        search: Option<String>,
    },

    /// Pull the catalog and pricing from the Hub
    Sync,

    /// Currencies and exchange rates in use
    Currency,
}

#[derive(Debug, Subcommand)]
pub enum ImportCmd {
    /// Read `~/.cc-switch` and migrate its providers in
    CcSwitch,
}

#[derive(Debug, Args)]
pub struct CacheExperimentArgs {
    /// Window length in days
    #[arg(long, default_value_t = 7)]
    pub days: i64,

    /// Restrict to one agent
    #[arg(long)]
    pub agent: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum RulesCmd {
    /// Write the insights report's rules into the agent's instruction file
    /// (CLAUDE.md / AGENTS.md). Gated by the Features panel's rule injection
    /// flag.
    Apply {
        /// The agent whose instruction file gets the rules (e.g. claude, codex)
        agent: String,
        /// Window the insights cover
        #[arg(long, default_value_t = 7)]
        days: i64,
    },

    /// Strip the injected block — a strip while the markers survive, a restore
    /// from the backup when they do not
    Remove {
        /// The agent whose instruction file is cleaned
        agent: String,
    },

    /// The rules **you** write: kept in this machine's local library, written
    /// into an agent's instruction file by `rules apply` (its own marked block,
    /// so removing one never removes the other).
    ///
    /// No flags prints the library; `--rule` replaces it; `--clear` empties it.
    User {
        /// One rule (repeatable). Replaces the library.
        #[arg(long = "rule", value_name = "TEXT")]
        rule: Vec<String>,

        /// Empty the library instead of replacing it
        #[arg(long, conflicts_with = "rule")]
        clear: bool,
    },

    /// Whether rules are applied to the agent, and which
    Status {
        /// The agent to report on
        agent: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum LogsCmd {
    /// List requests, newest first
    List(LogsListArgs),

    /// One request in full, including bodies
    Show {
        /// The row id shown by `logs list`
        id: i64,
    },

    /// Write the matching requests to a CSV file
    Export(LogsExportArgs),

    /// Delete every logged request
    Clear {
        /// Required: this deletes the whole log, not a filtered slice
        #[arg(long)]
        yes: bool,
    },

    /// Drop the captured bodies of requests that carry a secret, keeping the
    /// rows themselves
    ///
    /// The metadata — when the request ran, which model, what it cost — is not
    /// the secret; the body is. A redacted row keeps all of that, loses its
    /// bytes, and gains a note saying the operator removed them.
    Redact(LogsRedactArgs),

    /// Print where the gateway keeps its own log files
    Dir,
}

#[derive(Debug, Args)]
pub struct LogsListArgs {
    #[command(flatten)]
    pub filter: LogFilterArgs,

    #[arg(long, default_value_t = 1, value_name = "N")]
    pub page: i64,

    #[arg(long, default_value_t = 20, value_name = "N")]
    pub page_size: i64,
}

#[derive(Debug, Args)]
pub struct LogsExportArgs {
    /// Where to write the CSV. The file is the payload, so this is required.
    #[arg(long, value_name = "PATH")]
    pub out: PathBuf,

    #[command(flatten)]
    pub filter: LogFilterArgs,
}

/// What to redact. The literal comes from a **file** rather than the command
/// line on purpose: an argument is in the shell's history and in `ps`, and the
/// whole point of this command is that the string must not be written down
/// anywhere new.
#[derive(Debug, Args)]
pub struct LogsRedactArgs {
    /// A log id shown by `logs list`, repeatable
    #[arg(long = "id", value_name = "N")]
    pub ids: Vec<i64>,

    /// A file holding the secret: every row whose captured body contains its
    /// text (trimmed) is selected
    #[arg(long, value_name = "PATH", conflicts_with = "ids")]
    pub literal_file: Option<PathBuf>,

    /// Report what would be redacted, and redact nothing
    #[arg(long)]
    pub dry_run: bool,

    /// Required: this cannot be undone
    #[arg(long)]
    pub yes: bool,
}

/// The shared log filter. `--from` is inclusive and `--to` exclusive, matching
/// the store's half-open range.
#[derive(Debug, Args)]
pub struct LogFilterArgs {
    #[arg(long, value_name = "AGENT")]
    pub agent: Option<String>,

    #[arg(long, value_name = "PROVIDER")]
    pub provider: Option<String>,

    /// ok | error
    #[arg(long, value_name = "STATUS")]
    pub status: Option<String>,

    /// RFC3339, inclusive
    #[arg(long, value_name = "RFC3339")]
    pub from: Option<String>,

    /// RFC3339, exclusive
    #[arg(long, value_name = "RFC3339")]
    pub to: Option<String>,

    /// Only the traffic one session id named (the same id `kiwano sessions`
    /// lists)
    #[arg(long, value_name = "ID")]
    pub session: Option<String>,
}

#[derive(Debug, Args)]
pub struct DashboardArgs {
    /// today | 7d | 30d | all
    #[arg(long, default_value = "7d", value_name = "WINDOW")]
    pub window: String,

    #[arg(long, value_name = "PROVIDER")]
    pub provider: Option<String>,

    #[arg(long, value_name = "AGENT")]
    pub agent: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum GatewayCmd {
    /// Start a gateway, adopting one that is already running
    Start,

    /// Ask the running gateway to stop
    Stop,

    /// Stop the running gateway and start a fresh one
    Restart,
}

#[derive(Debug, Subcommand)]
pub enum RoutesCmd {
    /// Every agent's strategy and candidate order
    List,

    /// Set an agent's selection strategy
    Strategy {
        agent: String,

        /// single | failover | roundrobin | timewindow | quota
        kind: String,

        /// quota: the threshold value
        #[arg(long, value_name = "N")]
        limit: Option<f64>,

        /// quota: what the threshold counts
        #[arg(long, value_name = "UNIT", default_value = "requests")]
        unit: String,
    },

    /// Set the candidate order; the argument order becomes priority 0..n
    Reorder {
        agent: String,

        #[arg(required = true, value_name = "PROVIDER_ID")]
        provider_ids: Vec<String>,
    },

    /// Copy another agent's strategy and candidate order onto this one
    Apply {
        #[arg(long, value_name = "SOURCE")]
        from: String,

        #[arg(long, value_name = "TARGET")]
        to: String,
    },

    /// One candidate binding
    #[command(subcommand)]
    Binding(BindingCmd),
}

#[derive(Debug, Subcommand)]
pub enum BindingCmd {
    /// Add a candidate at the tail of the queue
    Add { agent: String, provider_id: String },

    /// Remove a candidate
    Remove { agent: String, provider_id: String },

    /// Change a candidate's roundrobin weight or timewindow window
    Set {
        agent: String,
        provider_id: String,

        /// roundrobin: relative weight (>= 1)
        #[arg(long, value_name = "N")]
        weight: Option<i64>,

        /// timewindow: local window, HH:MM-HH:MM
        #[arg(long, value_name = "HH:MM-HH:MM")]
        window: Option<String>,

        /// timewindow: drop the window (matches any hour)
        #[arg(long, conflicts_with = "window")]
        no_window: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ProbeCmd {
    /// TCP connect time to an endpoint
    Latency { endpoint: String },

    /// Ask an endpoint whether it answers, and how
    Endpoint {
        #[arg(long, value_name = "PROTOCOL")]
        protocol: String,

        #[arg(long, value_name = "URL")]
        endpoint: String,

        /// Optional: without one, 401/403 still proves the route exists
        #[arg(long, value_name = "KEY")]
        key: Option<String>,
    },

    /// The model ids an endpoint advertises (needs a key)
    Models {
        #[arg(long, value_name = "PROTOCOL")]
        protocol: String,

        #[arg(long, value_name = "URL")]
        endpoint: String,

        #[arg(long, value_name = "KEY")]
        key: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum AgentsCmd {
    /// Every agent this store knows: the built-in ones and your own
    ///
    /// Custom agents are routes rather than installations — a name, a key and a
    /// strategy — so they have no config file and nothing to detect. Bind one to
    /// providers with `routes binding add`.
    List,

    /// Define your own agent: a named route with its own key
    ///
    /// Nothing is written anywhere but this database. Point any client at the
    /// gateway with the printed key and it routes by this agent's strategy.
    Add {
        /// Display name; the id is derived from it and never changes
        #[arg(long, value_name = "NAME")]
        name: String,
        /// What this route is for, e.g. "cheap by day, batch at night"
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
        /// What this agent's clients speak: anthropic, openai or gemini
        ///
        /// A label: nothing routes or validates by it yet. Omitting it means
        /// the agent does not say, which is not the same as picking one.
        #[arg(long, value_name = "PROTOCOL")]
        protocol: Option<String>,
    },

    /// Delete a custom agent, its route and its key
    ///
    /// Usage and request logs stay: the history of what ran is not the route.
    Remove { id: String },

    /// Which agents are installed on this machine
    Detect,

    /// Version strings for the installed CLI agents
    ///
    /// Slow by construction: one `--version` subprocess per agent. The agents
    /// themselves are found the same way `detect` finds them — through the
    /// user's shell on unix, and the well-known install locations everywhere.
    Versions,

    /// Route an agent through the local gateway, backing up its config first
    ///
    /// Mints the agent's placeholder key if it has none — without it the
    /// gateway refuses the agent's requests, because it only routes keys it
    /// issued itself.
    Takeover { agent: String },

    /// Restore an agent's configuration from its takeover backup
    Restore { agent: String },
}

#[derive(Debug, Subcommand)]
pub enum ProvidersCmd {
    /// List providers
    List {
        /// Only providers bound to this agent
        #[arg(long, value_name = "AGENT")]
        agent: Option<String>,
    },

    /// Add a provider
    Add(Box<AddArgs>),

    /// Make a provider the primary for an agent (switches it to single strategy)
    Use {
        provider_id: String,
        #[arg(long, value_name = "AGENT")]
        agent: String,
    },

    /// Delete a provider; a bound agent promotes its next candidate
    Remove { provider_id: String },

    /// Change a provider in place, keeping its id — and so every binding to it
    Edit(Box<EditArgs>),

    /// Declare what a provider charges for a model, per million tokens
    ///
    /// The rates only the user can supply: the Hub prices the models of *its*
    /// catalog entries, so a provider that names none has no published price —
    /// and an imported row, which names a model and no provider, has nothing else
    /// to go on. This is therefore also the escape hatch for a model name the Hub
    /// cannot price (a plan's own name, say), which is where `history import`
    /// points when it reports rows it could not cost.
    Price {
        provider_id: String,

        #[arg(long, value_name = "MODEL")]
        model: String,

        /// Input rate, per million tokens
        #[arg(long, value_name = "AMOUNT", required_unless_present = "clear")]
        input: Option<String>,

        /// Output rate, per million tokens
        #[arg(long, value_name = "AMOUNT", required_unless_present = "clear")]
        output: Option<String>,

        /// Cache-read rate. Omitted is zero, which is what a vendor that charges
        /// nothing for that bucket means — not the input rate.
        #[arg(long, value_name = "AMOUNT")]
        cache_read: Option<String>,

        /// Cache-write rate. Omitted is zero, as above.
        #[arg(long, value_name = "AMOUNT")]
        cache_creation: Option<String>,

        /// Cache-write rate for an hour-long cache entry, where the vendor
        /// charges a different one. Omitted means the cache-write rate above
        /// covers both — not zero, which would say that write is free.
        #[arg(long, value_name = "AMOUNT")]
        cache_creation_1h: Option<String>,

        /// The currency all of this provider's declared prices are in. Defaults
        /// to the one already stored, or the provider's own.
        #[arg(long, value_name = "CODE")]
        currency: Option<String>,

        /// Drop this model's declaration instead of setting one
        #[arg(
            long,
            conflicts_with_all = ["input", "output", "cache_read", "cache_creation", "cache_creation_1h"]
        )]
        clear: bool,
    },

    /// Park a provider: out of every route, keeping its row and its key
    ///
    /// The agents bound to it fall through to their next candidate, exactly as
    /// if the row had been deleted — without losing the credential, the limits
    /// or the usage history.
    Disable { provider_id: String },

    /// Put a parked provider back into its routes
    Enable { provider_id: String },

    /// Ask an endpoint whether it answers, before committing to it
    #[command(subcommand)]
    Probe(ProbeCmd),

    /// Query a plan provider's quota windows (needs a `plan_query` configured)
    Quota {
        provider_id: String,

        /// Bypass the short-lived cache and ask the endpoint again
        #[arg(long)]
        force: bool,
    },
}

/// Every field optional: only what is given is changed. Absent means "keep",
/// which is why this is a read-modify-write against the stored row rather than
/// a fresh `NewProviderInput`.
#[derive(Debug, Args)]
pub struct EditArgs {
    pub provider_id: String,

    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    #[arg(long, value_name = "URL")]
    pub endpoint: Option<String>,

    /// New upstream key. Omit to keep the stored one.
    #[arg(long, value_name = "KEY")]
    pub key: Option<String>,

    #[arg(long, value_name = "PROTOCOL")]
    pub protocol: Option<String>,

    /// Which OpenAI wire this endpoint serves: chat | responses | both
    #[arg(long, value_name = "WIRE")]
    pub openai_wire: Option<String>,

    #[arg(long, value_name = "BILLING")]
    pub billing: Option<String>,

    #[arg(long, value_name = "N")]
    pub limit: Option<f64>,

    #[arg(long, value_name = "UNIT")]
    pub unit: Option<String>,

    #[arg(long, value_name = "PERIOD")]
    pub reset: Option<String>,

    /// Replace the bound agents with exactly these (repeatable).
    /// Omit to leave the current set alone.
    #[arg(long = "bind", value_name = "AGENT")]
    pub bind: Vec<String>,

    /// Unbind from every agent
    #[arg(long, conflicts_with = "bind")]
    pub no_bind: bool,

    #[command(flatten)]
    pub forward: ForwardArgs,

    /// Drop every custom header
    #[arg(long, conflicts_with = "headers")]
    pub no_headers: bool,

    /// Remove the configured proxy, so this provider goes direct again
    #[arg(long, conflicts_with = "proxy")]
    pub no_proxy: bool,

    /// Remove the configured plan query, so `providers quota` has nothing to ask
    #[arg(long, conflicts_with = "plan_query")]
    pub clear_plan_query: bool,
}

/// The flags `providers add` accepts. They map onto the app's
/// `NewProviderInput`, which is why the vocabulary is the app's (`plan`/`payg`/
/// `unl`) rather than the older CLI's — the store rows the two write are then
/// identical.
#[derive(Debug, Args)]
pub struct AddArgs {
    #[arg(long, value_name = "NAME")]
    pub name: String,

    #[arg(long, value_name = "URL")]
    pub endpoint: String,

    /// Upstream API key. Omitted means the provider has none yet.
    #[arg(long, value_name = "KEY")]
    pub key: Option<String>,

    /// anthropic | openai | gemini
    #[arg(long, default_value = "openai", value_name = "PROTOCOL")]
    pub protocol: String,

    /// Which OpenAI wire this endpoint serves: chat | responses | both.
    ///
    /// `chat` means an agent's `/v1/responses` request (Codex) is converted to
    /// Chat Completions for this provider; `responses` means the reverse is
    /// refused rather than guessed; `both` (the default) passes whatever arrives
    /// through and lets the vendor answer.
    #[arg(long, value_name = "WIRE")]
    pub openai_wire: Option<String>,

    /// plan | payg | unl (subscription | metered | unlimited also accepted)
    #[arg(long, default_value = "payg", value_name = "BILLING")]
    pub billing: String,

    /// Spending cap for `--billing payg`. Rejected for plan providers, whose
    /// quota is tracked from the plan query instead.
    #[arg(long, value_name = "N")]
    pub limit: Option<f64>,

    /// Unit of `--limit`: requests | wan_tokens | a currency the Hub publishes a rate for
    #[arg(long, value_name = "UNIT")]
    pub unit: Option<String>,

    /// Reset cycle of `--limit`: monthly | weekly | yearly | none
    #[arg(long, value_name = "PERIOD")]
    pub reset: Option<String>,

    /// Bind the new provider as the primary for this agent (repeatable)
    #[arg(long = "bind", value_name = "AGENT")]
    pub bind: Vec<String>,

    #[command(flatten)]
    pub forward: ForwardArgs,
}

/// The forwarding and quota options both `add` and `edit` take.
///
/// Shared rather than duplicated because their semantics have to match: every
/// one of these is *part* of an object `vm` treats as an authoritative snapshot
/// — `advanced` and `plan_limits` are recomputed whole — so a caller that sets
/// one field must send the others it wants kept. `edit` fills those from the
/// stored row; `add` has nothing to fill from.
#[derive(Debug, Args)]
pub struct ForwardArgs {
    /// Upstream wait for response headers, seconds (1-3600)
    #[arg(long, value_name = "SECS")]
    pub timeout: Option<i64>,

    /// Same-provider attempts before the strategy layer moves on (0-5)
    #[arg(long, value_name = "N")]
    pub retries: Option<i64>,

    /// Extra request header, `Name: value` (repeatable).
    /// Merged after credential injection, so these can override it.
    #[arg(long = "header", value_name = "NAME: VALUE")]
    pub headers: Vec<String>,

    /// HTTP(S) proxy for this provider's upstream requests, e.g.
    /// `http://127.0.0.1:1087`. Other providers are unaffected.
    #[arg(long, value_name = "URL")]
    pub proxy: Option<String>,

    /// Additional endpoint for another protocol, `PROTO=URL` (repeatable)
    #[arg(long = "endpoint-extra", value_name = "PROTO=URL")]
    pub endpoint_extra: Vec<String>,

    /// plan: how much of the five-hour window may be used, per cent
    #[arg(long, value_name = "PCT")]
    pub plan_limit_5h: Option<f64>,

    /// plan: how much of the weekly window may be used, per cent
    #[arg(long, value_name = "PCT")]
    pub plan_limit_weekly: Option<f64>,

    /// Token-plan quota query, as JSON: `{"template":"kimi","fields":{…}}`.
    /// This is what `providers quota` reads.
    #[arg(long, value_name = "JSON")]
    pub plan_query: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum KeysCmd {
    /// List a provider's rotating keys (never printed in full), and what each
    /// entry of the pool has spent
    List {
        provider_id: String,

        /// Window for the spend column, in days. Omitted: 30 days.
        #[arg(long, value_name = "N")]
        days: Option<i64>,
    },

    /// Add a rotating key
    Add {
        provider_id: String,
        #[arg(long, value_name = "KEY")]
        key: String,
        #[arg(long, value_name = "LABEL")]
        label: Option<String>,
    },

    /// Delete a rotating key by its numeric id
    Remove { key_id: i64 },
}

#[derive(Debug, Subcommand)]
pub enum HistoryCmd {
    /// Read the agents' session files and send what they say to the gateway.
    ///
    /// Only what predates the gateway is imported: every request served since a
    /// takeover is already in the ledger, and the agents write their files either
    /// way, so importing those would count them twice.
    Import {
        /// Only these agents (claude | codex; repeatable). Omitted: all of them.
        #[arg(long = "agent", value_name = "AGENT")]
        agent: Vec<String>,

        /// Name this machine in the imported rows, instead of asking the
        /// system. Use it where the hostname is useless — a container's, or one
        /// that keeps changing — so the rows say which machine they came from.
        #[arg(long, value_name = "LABEL")]
        machine: Option<String>,

        /// Read and report, send nothing
        #[arg(long)]
        dry_run: bool,
    },
}

/// The filters `kiwano sessions` reads with. All optional; an omitted one is no
/// filter at all.
#[derive(Debug, Args)]
pub struct SessionsArgs {
    /// Only this project (the label the files imply, e.g. a repo directory).
    /// A session only the gateway saw has no project, so it is not shown.
    #[arg(long, value_name = "PROJECT")]
    pub project: Option<String>,

    /// Only this agent
    #[arg(long, value_name = "AGENT")]
    pub agent: Option<String>,

    /// Only sessions with activity in the last this many days
    #[arg(long, value_name = "DAYS")]
    pub days: Option<i64>,
}

#[derive(Debug, Subcommand)]
pub enum ClientsCmd {
    /// Every client key: handle, agent, label, limits, allowlists, and what it
    /// spent. Masks.
    List {
        /// Only keys that route as this agent
        #[arg(long, value_name = "AGENT")]
        agent: Option<String>,

        /// Window the spend column covers
        #[arg(long, default_value_t = 30, value_name = "DAYS")]
        days: i64,
    },

    /// One client key, by its handle (ck-…)
    Show {
        id: String,

        /// Window the spend figures cover
        #[arg(long, default_value_t = 30, value_name = "DAYS")]
        days: i64,
    },

    /// Mint a key for an agent. The key itself is printed once — copy it into
    /// the agent's config; nothing reads it back.
    Add {
        /// The agent this key routes as
        #[arg(long, value_name = "AGENT")]
        agent: String,

        /// A name for this client ("office laptop")
        #[arg(long, value_name = "LABEL")]
        label: Option<String>,

        /// Only these models (repeatable, case-insensitive). Omit for no
        /// restriction.
        #[arg(long = "model", value_name = "MODEL")]
        model: Vec<String>,

        /// Only these providers (repeatable, by provider id). Omit for no
        /// restriction.
        #[arg(long = "provider", value_name = "PROVIDER_ID")]
        provider: Vec<String>,

        /// A spend window, `PERIOD:LIMIT:UNIT` (repeatable) — e.g.
        /// day:100:requests, monthly:20:USD, weekly:5:wan_tokens. PERIOD is
        /// day|weekly|monthly|yearly|all; UNIT is requests|wan_tokens|<CUR>.
        #[arg(long = "window", value_name = "PERIOD:LIMIT:UNIT")]
        window: Vec<String>,
    },

    /// Drop a key, and with it its windows
    Remove { id: String },

    /// Give a key a new secret, keeping its handle, policy and spend history
    Rotate { id: String },

    /// Replace a key's spend windows. No --window clears them.
    Limits {
        id: String,
        #[arg(long = "window", value_name = "PERIOD:LIMIT:UNIT")]
        window: Vec<String>,
    },

    /// Set a key's name and allowlists. Omitting --model/--provider clears that
    /// list; omitting --label leaves the name alone.
    Policy {
        id: String,
        #[arg(long, value_name = "LABEL")]
        label: Option<String>,
        #[arg(long = "model", value_name = "MODEL")]
        model: Vec<String>,
        #[arg(long = "provider", value_name = "PROVIDER_ID")]
        provider: Vec<String>,
    },
}

#[derive(Debug, Args)]
pub struct UsageArgs {
    /// Window size in days
    #[arg(long, default_value_t = 7, value_name = "DAYS")]
    pub days: i64,

    /// Only this agent
    #[arg(long, value_name = "AGENT")]
    pub agent: Option<String>,
}

/// The window flags mirror `usage`: the insights report answers "how are my
/// agents working", and that question wants the same span `usage` reports on.
#[derive(Debug, Args)]
pub struct InsightsArgs {
    /// Window size in days
    #[arg(long, default_value_t = 7, value_name = "DAYS")]
    pub days: i64,

    /// Only this agent
    #[arg(long, value_name = "AGENT")]
    pub agent: Option<String>,
}
