# The `kiwano` command line

`kiwano` manages providers, agents and routes without the desktop app. It is a
client of the gateway, the same way the app is: everything it reads and writes
goes over the admin plane, and the gateway is the only process that opens the
shared database. It works on a host with no display at all — and, with
[two environment variables](remote-gateway.md), against a gateway on another
machine.

What it touches itself is this machine's own facts: where an agent's config lives
and whether it carries the gateway's key, and a small client-side database beside
the shared one for the directories you declared and the backups a takeover can be
undone from.

## Installing

On a Linux or macOS server, one command does the whole thing — binaries,
checksum verification, and the gateway registered as a service for your user:

```sh
curl -fsSL https://hub.kiwano.cc/install.sh | sh
```

It needs no root, and that is deliberate rather than convenient: `agents
takeover` rewrites an agent's config under its own `$HOME`, so the CLI and the
agent must be the same account. See [`packaging/INSTALL.md`](../packaging/INSTALL.md)
for what it does step by step, and for the machine-wide alternative.

## Globals

| Flag | Meaning |
| --- | --- |
| `--db <PATH>` | The SQLite file. Default `~/.kiwano/kiwano.db`, or `KIWANO_DB_PATH` |
| `--admin-socket <TARGET>` | Where the gateway's admin plane is: a socket path on unix, a pipe name on Windows. Default: `admin.sock` beside the database, or `KIWANO_ADMIN_SOCKET` |
| `--json` | Machine-readable output on stdout |
| `--quiet` | Suppress informational notes |
| `--data-port <PORT>` | The port an agent's config is pointed at when it is taken over. Default 8317, or `KIWANO_DATA_PORT` |
| `--home <PATH>` | The root agent config files live under. Default `$HOME` |

Globals are position-independent: `kiwano --json providers list` and
`kiwano providers list --json` are the same command.

## Output and exit codes

**stdout carries the payload and nothing else.** Under `--json` that is exactly
one JSON document, so `kiwano --json providers list | jq` works. Diagnostics —
the note after a route reload, warnings, errors — go to stderr, *including*
under `--json`.

Listings come out as tables, and the columns of numbers (request counts, token
counts, costs, latencies) are aligned to their right edge so they can be read by
magnitude:

```
+-------------------------+----------+--------+------------------+---------+---------------------------+
| ID                      | NAME     | PROTO  | ENDPOINT         | BILLING | AGENTS                    |
+-------------------------+----------+--------+------------------+---------+---------------------------+
| api-deepseek-com-271eb4 | DeepSeek | openai | api.deepseek.com | payg    | codex*,demo-route-00b40a* |
+-------------------------+----------+--------+------------------+---------+---------------------------+
```

A table is laid out to fit the terminal it is printed to: the widest columns
give up space, down to a floor of six characters, and cells that no longer fit
are elided with `…`. When the output is not a terminal — a pipe, a file — there
is no width to fit, so the table is written whole; set `COLUMNS` to say one
yourself (`COLUMNS=100 kiwano providers list`), which is also how a script gets
the narrow layout deliberately.

Errors are **not** emitted as a JSON object on stdout. Putting one there would
make a partially-successful pipeline ambiguous about which document it was
reading, and the exit code already carries the answer:

| Code | Meaning |
| --- | --- |
| `0` | Success |
| `1` | The answer is "no" — `status` with the gateway down. Not a failure: the store was read fine, there is simply no gateway to report on |
| `2` | Usage or validation error (clap's own parse failures use this too) |
| `3` | Runtime error: store, IO, admin plane, network |

## Command reference

Run `kiwano <command> --help` for the full flag list. The map below is the
shape, not every flag.

### Status

```
kiwano status              gateway, store, today's totals, and the blocked list
kiwano gateway start       start one, adopting an already-running gateway
kiwano gateway stop        ask the running gateway to stop (graceful: it checkpoints its WAL)
kiwano gateway restart     stop and start
```

`status` includes the providers the gateway is currently **refusing to route
to**, with its reason — `capped-1  1.00 of 1.00 requests this period`. That is
derived state which exists only while the gateway runs, so this is the only
place a shell can see it, and it is usually the answer to "why is nothing
routing".

On a systemd host, use `systemctl restart kiwanod` instead of the
`gateway` subcommands — see INSTALL.md.

### Providers

```
kiwano providers list [--agent AGENT]
kiwano providers add --name N --endpoint URL [--key K] [--protocol P]
                     [--openai-wire chat|responses|both]
                     [--billing plan|payg|unl] [--limit N --unit U] [--reset R]
                     [--bind AGENT]...
kiwano providers edit <ID> [any of the above]
kiwano providers use <ID> --agent AGENT      switch an agent, forcing single strategy
kiwano providers enable <ID>                 make it the current route, keeping the strategy
kiwano providers remove <ID>
kiwano providers quota <ID> [--force]        plan quota windows
kiwano providers price <ID> --model M --input X --output Y
                            [--cache-read Z] [--cache-creation W]
                            [--cache-creation-1h H] [--currency CODE]
kiwano providers price <ID> --model M --clear
kiwano providers probe latency|endpoint|models
```

`providers price` declares what a provider charges for one model, per million
tokens — the rates only you can supply, because the Hub prices the models of *its*
catalog entries and a provider that names none has no published price. A
provider's declarations are one currency and a whole list of models, so this
reads what is stored, folds the model in, and sends the set back whole:
declaring a price for a second model does not drop the first. `--clear` drops one.

It is also the escape hatch for a model name the Hub cannot price — a plan's own
name, say, which stands for whatever model the subscription currently grants.
`kiwano history import` reports the names it could not cost, and declaring a price
for one of them is what makes those rows count.

`--cache-creation-1h` is for a vendor that prices the two cache-write windows
differently (Anthropic: 1.25× input for five minutes, 2× for an hour; Kimi: ¥20
against ¥40). Leaving it out is **not** a zero — it says this provider charges one
write rate, so that rate covers both windows. The two counts are one bucket split:
the app bills the hourly slice at this rate and the rest at `--cache-creation`.

`--openai-wire` says which of the OpenAI family's two request shapes an OpenAI
provider serves, and it only matters when they differ:

- **`chat`** — only `/v1/chat/completions`. An agent's `/v1/responses` request
  (Codex, and whatever else speaks the Responses API) is converted to a Chat
  Completions request on the way out and the answer converted back.
- **`responses`** — only `/v1/responses`. A `/v1/chat/completions` request is
  refused with a reason rather than guessed at; that direction is not implemented.
- **`both`** (the default) — whatever arrives is passed through, and the vendor is
  the authority on what it serves. Every provider added before this flag existed
  is `both`, so nothing changes unless you say so.

If a `/v1/responses` request gets a 404 from a `both` provider, the request log's
notes say which declaration fixes it — that is the one failure here that only you
can diagnose, because a `base_url` cannot be asked what it speaks.

Both `add` and `edit` also take the forwarding and quota options:

```
--timeout SECS                 upstream wait for response headers (1–3600)
--retries N                    same-provider attempts before failover (0–5)
--header 'Name: value'         repeatable; merged after credential injection,
                               so these can override the injected credentials
--endpoint-extra PROTO=URL     repeatable; the same vendor on another protocol
--plan-limit-5h PCT            plan: share of the five-hour window
--plan-limit-weekly PCT        plan: share of the weekly window
--plan-query JSON              {"template":"kimi","fields":{…}} — this is what
                               `providers quota` reads
```

`edit` additionally takes `--no-headers` and `--clear-plan-query`.

A ceiling counts from where it can honestly start. With `--reset` (`monthly`,
`weekly`, `yearly`) that is the current window — the month is the month. With
**no reset** — a total — it is the moment you set the ceiling: it does not count
what the provider or agent had already spent before you asked to be capped, which
is also why imported history can never trip one. Editing a ceiling does not
restart it: a window that survives an edit keeps the date it was first set.

`providers edit` keeps the provider's **id**, which is why it exists: bindings,
rotating keys and usage rows all reference it, so remove-and-add is a different
operation. Only the flags you give are changed; everything else is carried over
from the stored row.

That carry-over is load-bearing for `--timeout`, `--retries`, `--header`,
`--endpoint-extra` and `--plan-limit-*`: each is *part* of an object the
underlying API recomputes as a whole, so an edit that names one still sends the
others. Renaming a provider does not clear its timeout.

Clearing is always explicit — `--no-headers`, `--clear-plan-query` — because an
absent flag means keep. `--key` works the same way: omitting it keeps the stored
key, it does not blank it.

`--plan-limit-*` is refused unless the provider is a plan (the underlying layer
silently drops the value otherwise, and a flag that does nothing is worse than
one that refuses). `--plan-query` is what makes `providers quota` able to ask
anything at all.

`--unit` says what a `--limit` counts: `requests`, `wan_tokens`, or a currency the
Hub publishes a rate for. That last one is checked rather than stored, and exits 2
with the currencies it does know: a limit is measured against costs priced in other
currencies, and one without a rate would be added to them at 1:1. A machine that
has never synced has no table at all, and takes `USD` and `CNY` — the two the Hub
publishes rates against.

### Rotating keys

```
kiwano keys list <PROVIDER_ID> [--days N]   masked; also what each entry spent
kiwano keys add <PROVIDER_ID> --key K [--label L]
kiwano keys remove <KEY_ID>
```

Rotating keys follow the provider's primary key. Rotation is **per session**:
a conversation keeps the key it started on (the upstream prompt cache is
scoped to the account a key belongs to), and new sessions spread across the
pool. Requests that name no session rotate per request.

A pool can hold keys from **different accounts** — give each a `--label` and
the spend table says which account spent what, in the currencies it spent them
in (never summed across currencies here; the Dashboard is the one place that
converts). The name a report shows is the label, or `#<id>` when there is
none, or `primary` for the provider's own key. The key itself is never
printed, exported, or recorded in a ledger.

### Rules

```
kiwano rules user [--rule TEXT]… [--clear]     the rules you write yourself
kiwano rules apply <AGENT> [--days N]          write them (and the insights advice) in
kiwano rules status <AGENT>                    what is in the file now
kiwano rules remove <AGENT>                    take both blocks back out
```

`rules apply` writes into the agent's own instruction file — `CLAUDE.md` for Claude
Code, `AGENTS.md` for the rest — inside marker comments, so removing is a strip
rather than a restore whenever the markers survive. Two blocks live there and they
are independent: **`insights`** (the advice `kiwano insights` derived, gated by
Settings → Features → rule injection) and **`yours`** (what you wrote). Removing one
leaves the other, and re-applying one cannot touch the other's lines.

**Your rules are one set per machine**, not per agent: a rule someone writes is
usually a convention they hold everywhere ("answer in Chinese", "never commit
without asking"). Which agents it reaches is `rules apply <agent>`'s decision — so
the library is written once and applied where you want it. `rules remove` takes
both blocks out but keeps the library, so the next `apply` puts them back;
`rules user --clear` is the act that empties the library itself.

Your rules do **not** depend on the insights half: they reach the file with no
findings and with rule injection switched off. That flag is about advice Kiwano
derived, not about what you wrote.

### History

```
kiwano history import [--agent claude|codex]… [--machine LABEL] [--dry-run]
```

The agents' own history, read from their session files and imported, so the
dashboard of a machine that installed Kiwano this morning has yesterday's spend on
it. A Claude Code session is read **whole**: the transcript, plus the subagent
transcripts it spawned (`<session>/subagents/agent-*.jsonl`), whose tokens are the
session's own — on a machine that uses agents they were a fifth of the usage and
were being missed. One transcript is one session, named by its **file**: the ids
inside it change when a conversation is compacted or resumed, and a ledger keyed
by those would list one conversation as several. `import` reads Claude Code's and Codex's transcripts and sends what they say;
the app runs the same scan once, on first launch. `--dry-run` reads and reports
without writing anything — the honest answer to "why is my dashboard still
empty?", since the files may simply not be where this machine expects them
(those lines go to stderr: a scan is exactly the command you pipe into `jq`).

Two things to know before reading the numbers:

- **Only what predates the gateway is imported.** Every request served since a
  takeover is already in the ledger, and the agents write their files either way;
  the boundary is each agent's own first metered row, so the same request is never
  counted twice. `import` reports how many rows that kept out.
- **The cost is an estimate.** The files carry tokens, not money, and an imported
  request has no provider whose declared price would apply — so each row is priced
  at the general rate for its model. On a machine that has never synced the Hub
  nothing is priced at all (the rows land with tokens and no cost); a later
  `history import` fills those in, because the import is idempotent.
- **Rows remember which machine they came from.** Two laptops can import into one
  gateway, and when they do, a merged ledger needs a way to tell whose rows are
  whose. The import records a machine **label** — whatever this machine could find
  about itself (its hostname, best effort) — and the report names it. It is a
  label, not an identity: two machines can share a name, a name can change, and a
  machine that cannot name itself records nothing (shown as `unnamed`). Traffic
  the gateway routed has no importing machine at all.

  `--machine LABEL` states the label instead of asking the system, for the
  machines whose own answer is useless: a container's hostname is a hex string,
  and a laptop's can change under it. What you pass is recorded as given.

What came in is listed by `kiwano sessions` (below), beside the traffic the
gateway itself routed.

### Sessions

```
kiwano sessions [--project P] [--agent A] [--days N]
```

`--days` keeps the sessions **active** in that window — a conversation begun ten
days ago and worked on yesterday belongs in a seven-day list. The list is read a
page at a time (`GET /api/sessions` takes `page` and `page_size`, 50 by default)
and this command walks the pages, so its table and its `--json` are complete
without any single response growing with a machine's history.

One row per session, from **two sources**, and the `SOURCE` column says which:

- `gateway` — the gateway routed its requests. It knows the requests, the tokens
  and the cost, and nothing about the project, the turns or the tools.
- `imported` — only the agent's own file has it (read by `kiwano history
  import`). It knows the project, the turns and the tools, and has no money: the
  files carry tokens, not cost.
- `both` — the id appears in both ledgers, which is the usual state of a session
  that ran after a takeover.

**The two sides are never added.** They describe overlapping-but-not-equal work —
a retry is one turn in the file and two requests in the gateway — so where both
have a field, one side wins and the others are left out rather than summed:
the **traffic** numbers win for requests, tokens and cost, and the **file**
numbers win for the project, the span, the turns and the tools. A `both` row's
token column is the gateway's count, not the file's plus the gateway's.

**`TOOLS` names the three most-used tools and their counts. The **calls
themselves** — one line each, with what the call did — are in `--json` (and on
the app's session page); the terminal column is a summary, not a log.

`TITLE` is the file's answer to "what was this about"**, and it prefers the
better source: the agent's own name for the conversation when its file carries
one (Claude Code writes an `ai-title` record and rewrites it as the session
develops, so the last one is the settled name), otherwise the opening user
message. A gateway-only session has no title at all — it has no file to ask.

A title is a **label, not the conversation**: the reader collapses it to one
line, bounds its length, and **drops** a title that trips the same credential
detector the gateway runs on outbound traffic. A session that opens with a key
pasted into it still imports; it just has no title.

The columns are:

```
TITLE  PROJECT  MACHINE  AGENT  SOURCE  LAST  REQ  TURNS  TOKENS (in/out/read/write)  COST  TOOLS
```

`REQ` is 0 for an `imported` row and `TURNS` is 0 for a `gateway` row: neither
side invents the other's count. `COST` is the traffic's spend, per currency and
never converted; `-` means the files knew of no traffic (not "free"), and a
session whose rows could not all be priced says so (`2.50 USD (+3 unpriced)`).
`LAST` is when the session was last active — the figure the list is ordered by,
and the one a reader scanning it is asking about. (The start of the span is in
`--json`, for anything that needs it; the column does not carry both, because a
recency list is not a timeline.)

`MACHINE` is the machine an imported row came from (see **History** above): the
label the importing client recorded for itself, `unnamed` when it could not name
itself, and `unnamed` again for a `gateway`-only row, which came through the
gateway rather than out of a file. It is a label for a reader, not an identity
two machines are told apart by with certainty.

A project is a **label** derived from the working directory the transcript
recorded — the repository's directory name, not a path, because the gateway is
never told this machine's layout. Because a `gateway`-only row has no project,
`--project` shows only sessions the files placed.

A footer says when the files were last scanned (or that they never were: run
`kiwano history import`).

### Client keys

```
kiwano clients list [--agent A]                 handles, agents, limits and allowlists
kiwano clients show <ID>                        one key by its handle (ck-…)
kiwano clients add --agent A [--label L]        mint one; the key is printed once
                   [--model M]… [--provider P]… [--window PERIOD:LIMIT[:UNIT]]…
kiwano clients remove <ID>
kiwano clients rotate <ID>                      new secret, same handle and budget
kiwano clients limits <ID> [--window PERIOD:LIMIT[:UNIT]]…   no --window clears them
kiwano clients policy <ID> [--label L] [--model M]… [--provider P]…
```

The data plane's credential: what an agent presents, and what it may do. One key
names one agent, and a second key for the same agent is a second budget — the
reason to have two is a laptop and a desktop running the same agent. A window is
`day:200:requests`, `monthly:20:USD` or `weekly:5:wan_tokens`; the unit may be
left off, which is `requests`. Over a window the gateway answers 429 with a
`Retry-After`; a model or provider outside a key's allowlists is 403. A model entry
may end in `*` to name a family (`claude-haiku-*`) — the only pattern form there
is; a `*` anywhere else is refused when you write it rather than stored as an entry
that matches nothing. Nothing
reads a stored key back: only `add` and `rotate` print one.

`list` ends with **last used** — the last request the key carried, or `never` if
it has carried none. That is the column a revocation decision turns on, so the
two states are kept apart: `never` is a key that was minted and not used, while a
date is a key that was used and may have stopped. It is read from the metered
rows, so it only knows traffic that went through this gateway.

### Agents

```
kiwano agents detect                    which agents are installed
kiwano agents versions                  version strings (slow: one subprocess each)
kiwano agents takeover <AGENT>          route it through the gateway, backing up its config
kiwano agents restore <AGENT>           put the original config back
kiwano agents list                      built-in and user-defined agents, with keys
kiwano agents add --name NAME [--note TEXT] [--protocol P]
                                        define your own agent: a named route with its own key
kiwano agents remove <ID>               delete it and its key (its usage history stays)
```

`takeover` is the command that makes a server usable. It imports the provider
the agent is currently configured with, mints the agent's placeholder key, and
rewrites the agent's own config to point at the gateway. The key matters: the
data plane only routes keys it issued itself and refuses anything else with a
401, so pointing an agent at the gateway by hand does not work.

It prints the placeholder key, because that is the one part of the result that
is invisible from outside.

`takeover` writes under `--home`, so run it as the user whose config you mean —
or pass `--home` explicitly for a service account.

`agents add` is the other way to get a route: an agent Kiwano cannot detect and
does not rewrite anything for. You get a name, an id, a key and a strategy to
bind providers to — nothing on disk changes, so point a client at the gateway
with the printed key. `agents list` prints `-` for the key of an agent that has
none yet, and `--json` carries every field on the row.

`--protocol` records what that agent's clients speak: `anthropic`, `openai` or
`gemini`. Omitting it means the agent does not say, which is a different answer
from any of the three and is what `agents list` shows as `-`. It is a **label** —
nothing routes, converts or validates by it; the wire format of a request is
decided by the path it arrives on.

### Routes

```
kiwano routes list
kiwano routes strategy <AGENT> single|failover|roundrobin|timewindow|quota
                               [--limit N --unit requests|tokens]
kiwano routes reorder <AGENT> <PROVIDER_ID>...
kiwano routes apply --from SOURCE --to TARGET
kiwano routes binding add|remove <AGENT> <PROVIDER_ID>
kiwano routes binding set <AGENT> <PROVIDER_ID> [--weight N] [--window HH:MM-HH:MM] [--no-window]
```

`routes reorder` takes the candidate order as arguments: the order you write
them in becomes priority 0, 1, 2…

The quota payload is validated by the gateway's own parser, so a config the CLI
writes cannot be one the engine would silently reinterpret. `--limit` on a
strategy that ignores one is rejected rather than accepted as a no-op.

### Usage and logs

```
kiwano usage [--days N] [--agent AGENT] [--provider ID]
kiwano dashboard [--window today|7d|30d|all] [--provider ID] [--agent AGENT]
kiwano insights [--days N] [--agent AGENT]
kiwano alerts [--mark-notified]

kiwano logs list [--agent A] [--provider P] [--status ok|error]
                 [--from RFC3339] [--to RFC3339] [--session ID]
                 [--page N] [--page-size N]
kiwano logs show <ID>
kiwano logs export --out PATH [same filters] [--include-bodies]
kiwano logs clear --yes
kiwano logs dir
```

`--from` is inclusive and `--to` exclusive, matching the store's half-open
range. `--session` takes the id one request carried — the same string `kiwano
sessions` lists it under — so a row there can be opened here.

`insights` is the one-page report about *how* the tokens are being spent: a
per-agent scorecard (cache hit rate, session context growth, reasoning share,
retries), rule findings tagged `cache` / `bloat` / `retry` / `overhead`, and
the sessions whose context grew the most. Every finding carries the
`request_logs` ids behind it — reopen one with `kiwano logs show <ID>` — and
everything is computed locally from the log: bodies are sampled to measure
the fixed tools/system payload, but they never leave this machine, and no
amounts appear anywhere (cost is the dashboard's job). The global `--json`
flag yields the same report for machine consumption.

`alerts` is **read-only by default**. The dedup key it would otherwise write is
the same one the desktop app consults before raising a notification, so a
scripted poll would silently swallow the alert you were waiting for. Pass
`--mark-notified` if you genuinely want the CLI to take over delivery.

`logs clear` requires `--yes`: the app confirms with a dialog, and a flag is the
equivalent for a shell with no TTY.

### The database file

```
kiwano db stats
kiwano db vacuum [--dry-run]
```

`db stats` reports the footprint in four parts: what the file takes on disk,
what is in use, what is free (pages freed by a prune or a clear, kept for
reuse), and the size of the captured bodies. It goes over the admin plane like
every other read, because the CLI still never opens the daemon's database, so
it answers only while the gateway is running.

`db vacuum` rewrites the file to only the pages in use. It needs an exclusive
lock and therefore **requires the gateway to be stopped** — it checks by asking
the daemon, and refuses with the command to run rather than attempting the
rewrite anyway. `--dry-run` says how much it would return without doing it.

The bodies that dominate the file are stored deduplicated: a chat client resends
its whole conversation on every turn, so each turn is split into chunks and a
repeated chunk is stored once. A database written before that change converts
itself in the background on the first run after upgrading; `db stats` reports
the conversion until it has no rows left to do.

### Settings, config and catalog

```
kiwano settings get
kiwano settings set --key KEY=VALUE [--key ...] [--patch JSON]

kiwano config export --out PATH [--include-keys]
kiwano config import --file PATH
kiwano import cc-switch

kiwano catalog list [--tag official|aggregate|third|free] [--search QUERY]
kiwano catalog sync
kiwano catalog currency
```

Values to `settings set` are parsed as JSON when they parse, so
`--key cost_alert=false` is a boolean and `--key log_retention_days=30` a
number.

Two body limits are easy to confuse, and they are not the same one:

- **Request admission** (`max_body_bytes`, "Request admission" in the app's
  Settings) is the largest inbound request the gateway will accept. Default
  **32 MiB**; any other value is held between 1 MiB and 256 MiB, and `0` means
  the default. A request that crosses it is refused with **413** while its body
  is being read — no route is resolved and nothing is forwarded — and the
  refusal is written to the request log with the agent, session and size it
  carried, so a client's "413 Payload Too Large" has a visible cause. Both the
  client and the log get the ceiling itself ("over this gateway's 32 MiB
  admission limit") and the setting that moves it, rather than a bare "length
  limit exceeded". A body whose transfer breaks part-way is **400**, not 413:
  only a body that actually crossed the cap is refused as too large. Raising
  the cap costs memory for every request in flight, because the body is
  buffered whole so it can be metered and repaired before it leaves.
- **Body size limit** (`log_max_body_bytes`) caps what is *stored*, not what is
  accepted: a body over it is kept truncated. `0` stores every byte.

A request whose body is compressed (`Content-Encoding: gzip`, `br`, …) is
refused with **415**. Kiwano reads request bodies itself — to meter them and to
check a client key's model allowlist — and it has no request-side decompressor,
so a compressed body would be metered and allowlisted against bytes it never
parsed. Agents do not compress request bodies; a client that does is outside
what this gateway speaks.

`config export --include-keys` writes live credentials and the file is created
owner-only (`0600`) for that reason. `config export` without the flag is safe to
keep in version control; the two round-trip through `config import`, which
merges by name and endpoint rather than overwriting.

`import cc-switch` reads `~/.cc-switch/cc-switch.db` (the v3.20+ SQLite, opened
for reading) or the older `~/.cc-switch/config.json`, and writes only to
Kiwano's own database. Nothing under `~/.cc-switch` is modified or deleted, so
the two can sit side by side while you decide.

It maps all eight apps it knows — claude, claude-desktop, codex, grokbuild,
opencode, openclaw, hermes and pi — onto the agent of the same name, and
whichever provider was *current* in cc-switch becomes that agent's primary
binding, so what migrates is the configuration you were actually running rather
than a list of candidates to pick from again.

It is safe to run again, and safe to run next to a Kiwano you have already
been using. A provider already here for the same endpoint and protocol — one
you hand-added, or an earlier run's import — is *reused* rather than added a
second time, and its name, key and billing are left alone: the import only
fills in what was never there. An agent that already has a route is left on
it; only an agent with no route yet is imported onto, so a re-run can never
move an agent back onto something you have since switched it away from.

Two cases are reported instead of guessed at. cc-switch's `gemini` rows are
skipped: they target Gemini CLI, their settings are Gemini-shaped, and this
gateway speaks no protocol to import them as. A provider with no base URL or no
key is listed as skipped rather than created empty. Every skip carries its
reason.

`catalog list` reads the Hub cache and nothing else — there is no bundled copy, so
a machine that has never synced lists nothing rather than a stale catalog. Run
`catalog sync` first; that is what a fresh server should do before adding anything
from the shelf, and after it the cache serves offline like any other.

**There is no `catalog add`.** The shelf's one-click "Add" opens the provider
form prefilled from the entry — it does not call an API of its own, so the
capability is `providers add`, and the values come from `catalog list --json`:

```sh
kiwano catalog list --json --search deepseek
kiwano providers add --name DeepSeek --endpoint https://api.deepseek.com/anthropic \
    --protocol anthropic --billing payg --limit 50 --unit CNY --bind claude
```

The prefilling rules (a `payg` limit of 50, and the agent prebind some catalog
entries carry) live in the app's form, not in a shared layer. If that mapping
moves into `kiwano-core` later, this becomes a one-command shortcut — until
then it is a convenience the CLI does without, not a capability it lacks.

What the CLI *does* record is which entry a provider corresponds to, since that
is what prices its requests at the entry's own published rates. It is inferred
from the endpoint rather than asked for: `providers add` links the provider when
its endpoint names exactly one entry, and `catalog sync` does the same for
providers that have no link yet. Nothing is guessed — an endpoint that matches
no entry, or more than one (two entries sharing a host), stays unlinked and is
priced at the general rate.

## Upgrading

```
kiwano upgrade [--check | --dry-run] [--version TAG]
```

The app updates itself because it is a window with an installer attached. A
server has neither, and `upgrade` is what stands in for them: it asks the release
record for the newest version, and — unless told to stop at `--check` — downloads
the bundle for this platform, holds it to the digest the release declares, and
replaces the `kiwano` and `kiwanod` beside the running client.

- `--check` prints what is published and installs nothing. Useful from a cron
  job whose only job is to shout when something newer exists.
- `--dry-run` says what it would install, and downloads nothing.
- `--version v0.4.19` installs that release even though it is not newer — this is
  how a bad release is rolled back.

It refuses to install when the release declares no digest, when the download does
not match it, or when the bundle lacks either binary. Each binary is written
under a temporary name and renamed over the old one, so an interrupted upgrade
leaves the previous pair in place rather than a truncated executable.

**It does not restart the gateway.** Whether the daemon runs as a system unit, a
user unit, or a process someone started by hand is a fact only that machine
knows, and a restart in the wrong register is the `Restart=on-failure` fight
`INSTALL.md` warns about. The command prints the one that applies:

```
the running gateway is still the old build — restart it to pick this up:
  systemctl --user restart kiwanod
```

Until that runs, `kiwano --version` and the binary on disk are new while the
gateway answering `status` is still the old build — `kiwano status` prints the
daemon's own version on its first line, so the two can be compared directly.

On the newest release the download comes from the mirror `install.sh` uses, with
GitHub as the fallback; a pinned `--version` always comes from the release
itself, because the mirror's object names carry no version and would serve the
newest bytes regardless of what was asked for.

## How this maps onto the app

Every user-facing capability of the desktop app is reachable here except the
inherently graphical ones (tray, window, theme, notifications, i18n, in-app
self-update).

| App capability | Command |
| --- | --- |
| Gateway status + today's totals | `status` |
| Provider list / add / edit / delete | `providers list\|add\|edit\|remove` |
| Make a provider current | `providers enable`, `providers use` |
| Latency / endpoint / model probes | `providers probe …` |
| Plan quota rings | `providers quota` |
| Rotating API keys | `keys list\|add\|remove` |
| Agent routes + strategy | `routes list`, `routes strategy` |
| Candidate order, weights, time windows | `routes reorder`, `routes binding …` |
| Copy a route between agents | `routes apply` |
| Agent detection and versions | `agents detect`, `agents versions` |
| Takeover / restore | `agents takeover`, `agents restore` |
| Your own agents (named routes) | `agents list\|add\|remove` |
| Usage totals | `usage` |
| Dashboard trends | `dashboard` |
| Usage alerts | `alerts` |
| Request logs, detail, CSV export, clear | `logs …` |
| Log file location | `logs dir` |
| Settings | `settings get\|set` |
| Config export / import | `config export\|import` |
| cc-switch migration | `import cc-switch` |
| Catalog shelf + Hub sync + currencies | `catalog list\|sync\|currency` |
| Database footprint and compaction | `db stats`, `db vacuum` |
| Daemon lifecycle | `gateway start\|stop\|restart` |
| Update check and install | `upgrade [--check] [--version TAG]` |

What the app does not share with this: the progress event stream an update shows
in its window. `upgrade` downloads in one step and reports when it is done, which
is what a shell prompt has room for.

## Migrating from `kiwano-cli`

`kiwano-cli` is gone and there is no alias. Everything it did is under `kiwano`,
with two differences worth knowing:

1. **The billing vocabulary is the app's.** `--billing plan|payg|unl` is
   canonical; `subscription|metered|unlimited` still parse as aliases. For a
   **plan** provider, `--limit`, `--unit` and `--reset` are now rejected — a
   plan's quota comes from its plan query, and those flags used to write columns
   the app never reads.

2. **`--json` output is a single document on stdout.** Diagnostics moved to
   stderr, which fixes mutating commands: `kiwano-cli --json providers add … |
   jq` could not parse before, because the reload note was printed to stdout
   after the JSON.

Subcommands that moved:

| Was | Now |
| --- | --- |
| `kiwano-cli status` | `kiwano status` |
| `kiwano-cli providers use <ID> --agent A` | `kiwano providers use <ID> --agent A` (unchanged) |
| `kiwano-cli keys list\|add\|remove` | `kiwano keys list\|add\|remove` (unchanged) |
| `kiwano-cli usage --days N` | `kiwano usage --days N` (unchanged) |

The exit codes are new but the important one is unchanged in spirit: `status`
still exits `1` when the gateway is down.
