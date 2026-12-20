# Changelog

All notable changes to Kiwano are documented here.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

**Write the entry before the tag.** `scripts/release.sh --tag <version>` refuses
to tag a version that has no section here — and refuses one whose section is not
yet committed, since the tag is cut from the commit — because a tag is a release,
and a release nobody can read is not one. The usual shape is to move the
`[Unreleased]` items under a new `## [x.y.z] - YYYY-MM-DD` heading, commit that,
then tag.

The section *is* the release: the tag-triggered workflow copies it into the
GitHub release body, so this is what someone reads before downloading.

Releases up to and including 0.1.5 predate this file; their tags carry them.

## [Unreleased]

## [0.4.25] - 2026-12-21

**The version where an abandoned stream still counts, and Command Code requests
keep being answered.** Two gateway fixes: a stream that timed out left no usage
row behind, and Command Code's Provider API's new session-id requirement is
satisfied for clients that do not send a session header of their own.

### Fixed

- **A stream the gateway abandons is still metered.** When a stream went silent
  the timeout was written into the `usage` row's status column as
  `"stream_timeout"`, which the table's CHECK constraint rejects (`status IN
  ('ok','error')`). The insert failed at a warning and the row was lost: the
  request showed in Logs with its `stream_timeout` error kind, but was never
  counted in usage totals or spend. It is recorded as `error` now, with the
  timeout's name kept in the request log's `error_kind`.
- **Command Code requests carry a session id.** Command Code's Provider API
  requires a session id on `/v1/chat/completions`, `/v1/responses` and
  `/v1/messages` from 2026-12-23 (`400 session_id_required`). Agents that send
  a session header already had it passed through, but the gateway never sent
  the per-conversation hint it resolves for clients that state none (Pi's
  chat-completions builder, for one), so those requests would have been
  refused. For `api.commandcode.ai` upstreams the gateway now puts that hint
  under `CommandCode-Session-Id` when the request carries none of the session
  headers the API reads; a client-stated session header (including
  `CommandCode-Session-Id` itself) is left untouched. The provider latency
  probe sends a session id too, so testing one of these providers stops
  answering 400.

## [0.4.24] - 2026-12-13

**The version where the log list tells the right time, and a background failure
cannot take the app with it.** Two reports from one machine, one cosmetic and
one not: a request logged at 21:xx showed as 13:xx in the Logs list, and the app
would vanish from the tray with the gateway still serving — macOS holding a
Kiwano entry in the Dock, its menu offering to stop something the user had lost
the window to stop.

The first was a timezone: the log list sliced the stored UTC string instead of
converting, so it read eight hours behind every other screen. The second was a
crash — two SIGABRTs, both within half a second of a wake-triggered window
reload, the app dead but its daemon (a separate process) still answering. The
crash's exact site is still unknown; what this release does is make the next one
name itself, and remove the abort paths a background task should never have had.

### Fixed

- **The Logs list shows the reader's local time.** `fmtTime` cut the RFC3339
  string at `T`, and the stored stamp is UTC — so the list read eight hours
  behind Today's totals and Usage Trend, which bucket by `tz_offset_minutes`, and
  behind the sessions table, which already formatted through `Date`. One 21:xx
  request read as 13:xx there and 21:xx on the chart above it. It parses through
  `Date` now and formats from its local getters; an unparseable stamp comes back
  as-is rather than `NaN`.
- **A panic names its thread, location and backtrace.** The release profile is
  `panic = "abort"`, so a panic on any thread is the whole process — and the two
  crashes left only `panic in a function that cannot unwind` in the log, with no
  function named. The hook now records the thread, `file:line:col`, and a
  captured backtrace, so the next occurrence is diagnosable.
- **A background task can no longer abort the app.** The Hub sync unwrapped its
  blocking task with `.expect`, turning a panicked task into an app-wide abort
  from an optional background enhancement; it is matched and logged now. The
  tray's event-bridge locks recovered from poisoning instead of `.expect`-ing —
  a poisoned mutex of strings is still readable, and aborting the process for a
  menu line is the wrong trade.

## [0.4.23] - 2026-12-09

**The version where Quit means quit.** Closing Kiwano's window was designed to
leave the gateway serving — an agent pointed at the local port has to keep
working while the app is not on screen — and that rule was applied to *Quit* as
well. The result on macOS: quit the app and a `kiwanod` lived on with no tray
item, no window, and a Kiwano entry in the Dock that macOS keeps for a process
the app spawned, its menu offering "Stop background running" for something the
user had already asked to stop.

Quit now stops the gateway with it. Every way out — the tray's *Quit Kiwano*,
Cmd-Q, the Dock's Quit — goes through `POST /shutdown`, the graceful path that
checkpoints the database's write-ahead log and removes the socket, then exits.
Closing the window is unchanged; the updater's relaunch is exempt, because the
new build adopts the running gateway.

### Fixed

- **Quitting the app stops the gateway too.** The shutdown is driven from the
  run loop's exit event, the one place macOS's Cmd-Q, the Dock's Quit and the
  tray item all reach — AppKit's own quit gestures never produce the
  pre-exit event the code used to listen for. The watchdog is told first, or it
  would faithfully respawn the gateway in the seconds between `/shutdown` and
  the process leaving; that is how a "quit" used to leave a daemon running.
- **The docs CI gate no longer fails on a correct edit.** Each sitemap
  `lastmod` is its source file's last commit date, so it changes in the very
  commit that edits the page — no committed sitemap could match what the gate
  rendered. It now compares the URL list and leaves the dates to the site
  workflow, which re-renders on deploy.

## [0.4.22] - 2026-12-09

**The version where the docs stop drifting, and the sitemap stops lying.**
Nothing about the gateway or the app changed in this one — the binaries are
functionally 0.4.21. What did change is how the repository keeps its own record
honest, which is the kind of thing that only matters when it is wrong.

`site/docs/` is a committed build output of `docs/*.md`, and it silently fell
four releases behind: the site workflow re-renders on deploy, so kiwano.cc
always served current pages while the committed tree kept the circuit-breaker
era's text — describing a feature that had been deleted. A CI job now renders
into a temp tree and fails on any difference, so a docs edit that skips the
render is caught before it lands.

The same check exposed a second bug: the sitemap's `lastmod` is each source
file's last commit date, and Actions' default shallow clone made every page
claim today's date — the deployed sitemap had been telling crawlers that all 23
pages changed daily. Both workflows now check out full history.

### Added

- **A CI gate for the rendered docs (`docs` job).** `scripts/build-docs.mjs`
  gained `--check`: it renders through the same code path into a temporary
  directory, compares against `site/docs/` and `site/sitemap.xml`, and exits 1
  listing each file that is missing, stale, or differs. The renderer's one
  dependency is vendored, so the job installs nothing and takes seconds.

### Fixed

- **The committed docs were four releases stale.** `site/docs/` had not been
  regenerated since 2026-09-26; the deployed site was correct because it
  rebuilds, so only the repository copy rotted. Regenerating it drops the
  circuit-breaker paragraphs (`aff1561` deleted the breaker) and gains the
  database-file, body-limit and `kiwano upgrade` sections.
- **The sitemap reported every page as changed today.** Each page's `lastmod`
  is its source file's last commit date, read with `git log`, and a shallow
  clone answers every file with the newest commit's date. Both the `docs` CI
  job and the site deploy now check out with `fetch-depth: 0`; the deployed
  sitemap now carries the real dates (e.g. strategies: 2026-11-04).
- **A frontend test raced a disabled button.** The Copy button is rendered
  disabled until the request row arrives, and `findByRole` matches it in that
  state — so on a loaded CI runner the click landed on a disabled button and
  the notice never appeared; the release pipeline's CI leg went red on a race
  twelve local runs could not reproduce. The three copy tests now wait for the
  button to be enabled before clicking.

## [0.4.21] - 2026-11-29

**The version where the server learns to update itself.** The desktop app has
had an updater since its first release; the machine with no app on it has had
`curl … | sh` and nothing else. The installer's operation is now a command
that is already on the box: it reads the release record, downloads this
platform's bundle, holds it to the digest the release declares, and replaces
`kiwano` and `kiwanod` beside itself. `--check` reports and installs nothing,
`--dry-run` says what it would do, and `--version v0.4.19` installs a particular
release even though it is not newer — the way back from a bad one.

It stops at the binary replacement on purpose. Whether the gateway is a system
unit, a user unit or a hand-started process is the machine's business, and the
command prints the restart that applies rather than guessing and fighting
`Restart=on-failure`.

### Added

- **`kiwano upgrade` — the app's self-update, for a machine with no app.** The
  desktop app updates itself through Tauri's updater; a headless host had only
  `curl … | sh`, a script that has to be downloaded before it can be asked
  whether anything newer exists. `kiwano upgrade` asks the release record,
  downloads this platform's bundle, holds it to the digest the release declares,
  and replaces the `kiwano` and `kiwanod` beside itself — each by an atomic
  rename, so an interrupted upgrade leaves the old pair in place rather than a
  truncated binary. `--check` reports and installs nothing (a cron job's whole
  job); `--dry-run` says what it would install; `--version v0.4.19` installs a
  particular release even though it is not newer, which is how a bad one is
  rolled back. The newest bundle comes from the mirror `install.sh` uses with
  GitHub as the fallback; a pinned version comes from the release itself,
  because the mirror's names carry no version. It refuses a release with no
  declared digest, a download that does not match it, and a bundle missing
  either binary.

  It does **not** restart the gateway. Whether the daemon is a system unit, a
  user unit or a hand-started process is the machine's business, and a restart
  in the wrong register is the `Restart=on-failure` fight `INSTALL.md` warns
  about — so the command prints the one that applies instead. Until that runs,
  `kiwano --version` is new while the daemon answering `status` is still the old
  build; `kiwano status` prints the daemon's own version on its first line, so
  the two can be compared.

## [0.4.20] - 2026-11-28

**The version where the 32 MiB wall gets a handle.** The data plane refused any
request over a hard-coded 32 MiB, and the refusal was a dead end: a bare 413, a
request-log row with no agent, no session and a size of zero, and a message
reading "length limit exceeded" — no ceiling, no setting, nothing to act on. A
terminal-bench task that reads seventy screenshots resends all of them as base64
on every turn, and it crossed that wall while its context was nowhere near the
model's window.

The wall is still there — the gateway has to hold the whole body to meter it,
repair it and replay it — but its height is now yours. The other two findings
this release closes are about what may be spent before the gateway knows
anything: an unknown client key is refused at the door instead of after its
upload, and a body the gateway cannot decode is refused rather than forwarded as
binary that quietly parses to nothing.

### Added

- **The inbound body cap is a setting, not a constant.** The data plane refused
  any request over 32 MiB with a bare 413, and 32 MiB is not the model's window:
  a terminal-bench task that reads seventy screenshots resends all of them as
  base64 on every turn and crossed it while its context was still far from
  full. The wall stays — the gateway buffers the body to meter it and replay it
  upstream — but its height is now the operator's call: **Request admission** in
  the app's Settings, `max_body_bytes` in `kiwano settings`, default 32 MiB,
  held between 1 MiB and 256 MiB (`0` means the default). The meter's scan bound
  is the cap's *ceiling* rather than the default, so a body accepted at any
  configured cap is still a body that gets counted.
- **A refused request now says what it was.** The 413 row used to be written
  with a null agent, a null session and a size of zero — precisely the columns a
  reader looks to find what hit the wall. It now carries the agent the client
  key names, the session stated in a header, and the size the client declared in
  `Content-Length`, and it logs a line with the cap in force. The message itself
  names the ceiling — "over this gateway's 32 MiB admission limit" — and the
  setting that moves it, where it used to say only `length limit exceeded`: a
  wall with no height and no door.

### Fixed

- **An unknown client key is refused before its body is read.** The key gate ran
  after the whole body had been buffered, and nothing limits how many requests
  are in flight — so an unauthenticated caller could make the gateway hold its
  per-request memory cap, times however many sockets it opened. The key is now
  checked at the door (401) and the body read only for a caller that got past
  it. What the key is *allowed* — its models, providers, budget — still needs
  the body and is checked where it always was.
- **A compressed request body is refused with 415 instead of passed through.**
  `Content-Encoding: gzip`/`br` reached the upstream as raw bytes (a 400 nobody
  could attribute) while the session hint, the model read, the compat shim and a
  model allowlist all saw binary that parsed to nothing — a request metered as
  nothing and allowed to skip an allowlist. There is no request-side
  decompressor and adding one would rebuild on this machine exactly what the
  client compressed; the honest answer is to name the problem. Agents do not
  compress request bodies.
- **A request whose transfer broke is 400, not 413.** `to_bytes` reports "crossed
  the cap" and "the connection died" as the same error, so a client that dropped
  mid-upload was told its body was too large — and would go trim a body that was
  never the problem. The two are told apart at the source now, and only a body
  that actually crossed the cap is refused as too large.

## [0.4.19] - 2026-11-27

**The version where closing the window also closes the Dock icon.** A tray app
that keeps a tile in the Dock is telling two stories about itself: the tile says
open, the missing window says closed, and clicking the tile did nothing at all
because there was no window left to raise. macOS puts the Dock tile on the
*process*, not the window, so hiding the window was never going to take it
away. Now the close switches the app's activation policy — tray item stays, Dock
tile and menu bar go — and every way back in (the tray's *Open Kiwano*, `open -a
Kiwano`) hands the policy back before the window is shown.

### Fixed

- **Closing the window on macOS now takes the app out of the Dock too.** The
  close-to-tray setting hid the window but left the Dock tile, so a "closed"
  app still looked open there — and clicking the tile did nothing a window
  could show. The window's close now switches the app to
  `NSApplicationActivationPolicyAccessory` (no Dock tile, no menu bar, tray
  still there), and the tray's *Open Kiwano* switches it back to `Regular`
  before showing the window, because an accessory app's window arrives without
  a Dock tile or a menu bar. Reopening the closed app (`open -a Kiwano`) takes
  the same path as the tray item. The policy routes through
  `setActivationPolicy`, not tao's `TransformProcessType`-based dock visibility,
  which deliberately ignores a hide issued within a second of a show — a quick
  close-after-open would have left the tile behind.

## [0.4.18] - 2026-11-24

**The version that adds a 27th agent, and a way to take a secret out of the
audit trail.** Kilo Code CLI is OpenCode's fork — same provider schema, its own
config directory — and it joins the built-in list, with the one wrinkle that it
merges up to five global config files and the model selector need not live in
the same one as the endpoint; the takeover reads the selector across them and
writes the file that actually wins. And `kiwano logs redact` answers a request
that has been in the way of too many operators: a captured body that holds a
key should not stay in the database, but neither should the record that the
request happened disappear. The row keeps its columns and loses its bytes.

The two fixes in this release are both about not believing a shape. A gateway
note that was composed on one path and overwritten on another is now set before
any path can return past it; a PEM *header* quoted in prose is no longer read as
a private key.

### Added

- **Kilo Code CLI is a built-in agent.** `@kilocode/cli` (the `kilo` /
  `kilocode` binary) is OpenCode's fork: same provider schema, so the takeover
  writes the same `@ai-sdk/openai-compatible` entry and rewrites the
  `<provider>/<model>` selection, keeping the user's model id. What differs is
  where the file is — `$XDG_CONFIG_HOME/kilo` — and which one: Kilo merges up to
  five global configs (`config.json`, `kilo.json`, `kilo.jsonc`,
  `opencode.json`, `opencode.jsonc`, later winning), so the takeover picks the
  highest-priority one that exists, the only file a rewrite can take effect
  from, and creates `kilo.jsonc` when there is none. Because the selection can
  sit in a *different* one of those files than the endpoint (a common split:
  `model` in `kilo.jsonc`, `provider` options in `opencode.json`), the merged
  selector is read across the rest of them and carried into the file being
  written — otherwise the entry would land and select nothing, leaving the
  agent on its old provider while the UI said it was taken over. Kilo's own
  writer, by contrast, targets the first of `kilo.jsonc`/`kilo.json`/
  `opencode.jsonc`/`opencode.json`/`config.json`, which is not the same order —
  copying it would have put the entry in a file something else overrides. The
  first-takeover import merges the same files in the same order before resolving
  the selector, and reports nothing extractable if any of them will not parse,
  rather than importing a provider Kilo might not be using. `KILO_CONFIG`,
  `KILO_CONFIG_DIR` and `KILO_CONFIG_CONTENT` are not honored, for the reason
  OpenCode's two config variables are not: they add inputs, they do not move the
  global config. That makes 27 built-ins.
- **`kiwano logs redact` — drop a body that carries a secret, keep the row that
  records it.** The audit trail's metadata (when a request ran, which model,
  what it cost) is not the secret; the captured body is. So this is not a
  delete: the matching rows lose their bytes, keep every other column, and gain
  a note saying the operator removed them — a detail view that simply showed no
  body would be indistinguishable from a request whose capture never ran. The
  secret is named through a **file** rather than the command line, because an
  argument is in the shell's history and in `ps`; `--id` names rows already
  enumerated, and `--dry-run` reports what would be touched. Over the wire this
  is `POST /api/logs/redact`, with `GET` on the same path for the search that
  answers with ids only. Two details make it a removal rather than a hide:
  `secure_delete` is on for the deletes so SQLite overwrites the freed pages,
  and the body chunks are swept in the same transaction — which is what drops a
  chunk shared by every row that carried the same secret. The WAL is
  checkpointed afterwards, because until it truncates the old pages are still in
  `-wal`.

### Fixed

- **A request note is no longer lost when the request is converted or streamed.**
  On a machine whose provider is OpenAI-primary with an `anthropic` endpoint
  row, every `/v1/messages` request travels the conversion path, and those arms
  return before the compat shim runs and before the note was composed — so
  `request_notes` was never set for them at all. Every streamed request and
  every converted one recorded `NULL`, which meant a credential finding on any
  of them never reached the row the banner reads. The detector's line is now set
  before the endpoint is resolved, so no path can return past it, and the shim's
  lines are appended to it rather than assigned over it — what left the machine
  outranks what was rewritten on the way.
- **A PEM header alone is no longer a private-key finding.** The detector fired
  on `-----BEGIN ` followed by `PRIVATE KEY-----`, which is exactly the shape of
  a marker *quoted in prose* — a Cloudflare origin-certificate instruction, a
  `.env` template, a Firebase service-account snippet. It now requires a real
  base64 body (80 characters, JSON `\n`-escapes understood) after the header,
  and stops at the first byte that is not base64 — a closing parenthesis, a
  backtick, an ellipsis. Four header spellings with a body still fire; five
  prose shapes that used to fire no longer do.

## [0.4.17] - 2026-11-15

**The version where a window that slept comes back drawn, not blank.**
The window could return from sleep as a white canvas while the page kept
running — its status bar still moving, its timers and `requestAnimationFrame`
ticking, `fetch` still answering. What had died was WebKit's GPU process: on
wake it is judged unresponsive within about three seconds and killed, and its
replacement is killed the same way, so nothing the page paints afterwards
reaches the window. Seen twice on one machine — once from hibernate, once from
a display-only wake where the system never slept. Nothing in the page can see
that state, which was measured rather than assumed: killing the GPU process
under a live WKWebView left the document "visible", a WebGL context current, and
`takeSnapshot` returning fresh images. So the trigger is macOS's own wake
notification, and the recovery is a reload — the same thing quitting and
reopening does. The route survives because it lives in the URL hash; a
half-typed filter does not, and that is the cost.

### Fixed

- **A window that comes back from sleep is reloaded instead of staying blank.**
  The app listens for macOS's `NSWorkspaceDidWakeNotification` and
  `NSWorkspaceScreensDidWakeNotification` and reloads the window when the
  absence lasted 30 seconds or more, so a display that nodded off between two
  clicks does not throw the screen away. Sleep and wake notes are paired rather
  than timed, because a minimised window is App Napped and stops its timers for
  minutes at a time (measured: 169 s), which any wall-clock heuristic would
  misread as a sleep. The pairing also holds the two wake notes of one return to
  one answer — a system wake raises both. macOS only; Windows and Linux
  register nothing. See `app/src-tauri/src/wake.rs`.

## [0.4.16] - 2026-11-09

**The version where copying a large request log no longer freezes the app.**
The Copy button on a log's own page wrote through the webview's
`execCommand("copy")`, and WebKit lays the whole selection out and serializes it
on the main thread. Bodies are stored in full by default, so a coding agent's
six-megabyte request is the normal case, and every click on a large log left the
window answering nothing: measured in a real WKWebView with the same sequence,
0.5 s at 2 MB, 6.8 s at 7 MB and 37 s at 14 MB. Inside the app the text now goes
straight to the OS pasteboard, through a call whose cost does not depend on the
size of the log.

### Fixed

- **Copying a request log no longer freezes the window.** The write is native
  now — a Rust command backed by `tauri-plugin-clipboard-manager`, whose live
  clipboard also keeps the X11 selection alive past the call. The browser demo
  keeps the web path, since it has no native side, but refuses it past 256 KB
  rather than freezing a page it cannot copy.

- **The agent dialogs' copy buttons work in the app.** The small buttons beside
  an endpoint, a key or a command asked `navigator.clipboard`, which WKWebView
  does not provide, so the click silently did nothing. They go through the same
  native call as the log page now, and their tick appears only when the
  clipboard actually took the value.

## [0.4.15] - 2026-11-09

**The version where the route graph says what it costs, and a request looks
like a light.** The picture view on an agent's tab carried names, ranks and
wires, but none of the table's numbers: it could not say what a period had
cost, how much of a quota was gone, or whether anything was moving through it.
Each candidate now carries its billing tag, its amount and its request count
under its name, and a request is drawn as a light travelling the whole route —
agent → Kiwano → provider — over wires that stay neutral grey, so the light is
the only thing that moves.

Two answers for smaller screens in the same release: a request log's Copy
button says what it did, and Settings reports the database's footprint on disk.

### Added

- **Settings reports what the database costs on disk.** A row under **Local
  gateway** reads the store's footprint — `kiwano.db` plus the `-wal` and `-shm`
  beside it — in B/KB/MB/GB, through the same helper `kiwano db stats` uses, so
  the app and the CLI cannot disagree about it. The number is read when the page
  loads rather than polled: the file changes by bytes per request, and digits
  moving under a reader would report traffic rather than size.

- **A request log's Copy button says what it did.** The answer to the click is
  now a line beside the button — *Copied to clipboard* for four seconds, *Copy
  failed* when the clipboard refuses — instead of only the button's own label
  turning to "Copied" for 1.2 seconds. The line is a `role="status"` region, so
  a screen reader hears it without focus moving.

- **The route graph says what each candidate is costing.** The picture on an
  agent's tab carried names, ranks and wires but none of the table's numbers;
  each row now has them on the line under the name — the billing tag
  (PAYG / Plan / Local), what the period cost or how much of a quota or plan
  window is used, the window's request count and the cache share. The status
  verdict keeps the row's right edge. The line wraps rather than truncating:
  the column is a fixed share of the window, and an ellipsised amount is the
  one figure that line exists for.

- **A request lights the whole way in the route graph.** When a candidate
  records traffic, a light now travels agent → Kiwano → provider, the path the
  request itself took, instead of only the last leg brightening. It starts at
  the agent's edge and arrives at the provider inside 800 ms, and a second
  request restarts it from the agent rather than gliding on from where the
  first one stopped. The movement is a CSS keyframe: an SVG `<animate>` is
  timed against the document, so one inserted long after load fills frozen at
  its end value and never appears to move.

- **The route is dark grey at rest, and the request is the light.** Agent →
  Kiwano and Kiwano → provider used to be drawn in kiwi wherever a candidate
  was serving, so the picture carried a permanent bright line and the request's
  pulse had nothing to stand out from. Every wire is now the neutral line; a
  candidate carrying traffic is drawn at full strength and the ones behind it
  faint, and the only green on the canvas is the light itself. A request is
  told by that pulse alone — the extra glow that used to flash on the leg it
  landed on is gone, because the light arriving already says where it went.

## [0.4.14] - 2026-11-08

**The version where a captured body is stored once instead of once per turn.**
The request log keeps the bodies it forwards, and on a machine that drives a
chat client it had grown to tens of gigabytes. The reason is structural, not a
leak: a chat client resends the whole conversation on every turn, so a long
session posts the same growing prefix thousands of times and every copy was
stored in full — one session here had 12,347 turns, and two sessions held 63%
of everything ever logged. Retention could not help, because the newest bodies
were the largest.

A body is now split into content-defined chunks (a rolling hash, boundaries
that resynchronise after an edit rather than shifting every byte behind it),
and each chunk is stored once, compressed with zstd, keyed by its own hash.
What the row keeps is the ordered list of chunk hashes: sixteen bytes per
chunk, a few hundred bytes for a megabyte body. Measured end to end on this
machine's own database, 25.1 GiB of bodies from 32,338 requests became 278.7 MB
of chunks (**92x**), and after the conversion and a compaction the whole file
went from 25.9 GB to 660 MB. The rows read back byte for byte through both the
detail and the export paths.

Existing databases convert themselves. Schema v40 adds the layout columns and
the chunk table; rows written before it keep their text and still read
normally, and a background task converts them 200 rows at a time after
startup, so the first run after the upgrade neither blocks nor doubles the
file's size in one go.

### Added

- **`kiwano db stats`** — the file's footprint, what is in use, what is free,
  the chunk table's size and whether the conversion has finished. It reads over
  the admin plane, because the CLI still never opens the daemon's database.
- **`kiwano db vacuum [--dry-run]`** — compact the file, reclaiming the pages
  freed by pruning. `VACUUM` needs an exclusive lock, so this refuses while the
  gateway is running (and says to stop it first) rather than risk rewriting a
  file that is being served.
- **`GET /api/db/stats`** on the admin plane, which is what the command above
  reads.

### Fixed

- **Reading the admin token no longer opens the database for writing.** The
  lookup went through `Store::open`, which migrates — so any client that asked
  its daemon for a token was also the process that upgraded the schema, and a
  test run with no database path set resolved the real install's file and moved
  it forward. The lookup is now a read-only connection over the two rows it
  needs, and two tests pin it: one that the schema and table set are unchanged
  afterwards, one that a token still sitting in the write-ahead log (where it is
  until the daemon checkpoints) is still read.

### Changed

- **`request_bodies` stores layouts, not text** (schema v40). The
  `request_body` / `response_body` columns stay, holding the text of rows that
  have not been converted yet.
- **A prune or a cleared log now collects the chunks nothing refers to.** The
  collection is a mark-and-sweep run inside the same transaction: it reads
  every stored layout, then deletes the chunk hashes it did not see. There are
  no reference counts, so a chunk leaked by any path is reclaimed the next time
  anything sweeps.

## [0.4.13] - 2026-11-07

**The version where a provider's page says how full the window was.** A
request list tells you what a request cost; it does not tell you whether the
conversation behind it was running out of room. "72,000 tokens" is comfortable
in a 1M window and nearly full in an 80k one, and the figure that makes the
difference — the model's context window — was published by the Hub and dropped
on the way in. Each row now reads `35%` against the window its model states, in
amber past 70% and red past 90%, with the pair behind it in the tooltip.

The percentage is the only part that needs care, and it is the part taken
straight from the data. A folded input (an OpenAI-shaped upstream, where the
prompt already contains the cached part) can never be smaller than a bucket
inside it; a fresh-only one routinely is — 70k cached against 800 new tokens.
So the reading is the numbers' own: a count at least as large as its cache
buckets is the whole prompt, anything less is the fresh part plus the buckets.
A vendor that publishes no window gets no denominator: the row shows the
prompt's own size in brackets instead of a percentage against a guess.

**And a link out of it.** "More" beside **Recent requests** opens the Dashboard
already filtered to that provider, so "all of them" is the same rows at full
length rather than a second log list grown on the provider's page. The filter
arrives as a seed — the picker can change it, and a provider with no traffic in
the window falls back to All instead of leaving a dead selection.

### Added

- **Context-window usage on a provider's page.** The Hub's `models.json` has
  always stated a `context` window per model; the price mirror kept the rates
  and dropped it. The mirror carries it now (schema v39, a nullable column), the
  seeder writes it and re-writes the row when only the window changes, and
  `ModelPrice` exposes it to the app. A model whose vendor states no window
  (a bit under a sixth of the published table) is `None`, which reads as "not
  published" and never as zero.
- **"More" on a provider's page**, navigating to `#dashboard/provider/<id>` —
  the Dashboard with its provider filter already set.

### Changed

- The **agent column** in a provider's recent requests no longer wraps: an id
  like `claude-code-reviewer` is one truncated line, with the whole value in the
  tooltip.

## [0.4.12] - 2026-11-04

**The version where the gateway stops remembering failures.** The failure
circuit breaker is gone. It was a per-agent, per-provider state machine that
stopped sending requests after four consecutive errors and reopened only after
a timeout — so a provider that started working again was still refused for a
minute, and a provider that had been fixed, re-keyed or moved behind a working
proxy stayed refused until someone found **Reset breaker** in the provider
dialog. Routing now answers a simpler question: is this binding enabled, and is
the provider under its billing limit? Nothing observed from traffic is
remembered between requests.

**And every provider row is drawn with the logo the catalog publishes for it.**
A provider's mark used to be inferred from its endpoint URL, and only that: a
Command Code provider — whose entry the Hub had illustrated all along — showed
a "C". A row linked to a catalog entry now wears that entry's logo, resolved
against the Hub like every other catalog image; the endpoint is asked only when
no entry names the provider, and the letter avatar is the last resort. The same
mark is used everywhere a provider appears: the list, its own page, the route
graph and the binding menus.

### Fixed

- **A provider's logo now comes from its catalog entry first.** The mark is the
  entry's published `logo` (as `ProviderVm.catalog_logo`), then the brand the
  endpoint host names, then the initial. A provider is matched to its entry by
  its link where one exists, and by endpoint URL for a row added before the
  catalog was ever synced.

### Removed

- **The failure circuit breaker.** Consecutive-failure counting, the
  open/half-open state machine, the half-open probe permit, the 429 cooldown and
  the separate 401/auth circuit are all deleted. A failing attempt now costs one
  round trip and is retried or failed over by the data plane as before; nothing
  is recorded about it, so a provider that recovers is used again on the very
  next request. A request can no longer be refused with `503 circuit_open`.
- **The 401 body replay.** A 401 from an upstream is passed back to the client
  as the upstream's own answer, and the request is not captured and re-sent
  elsewhere on the strength of it.
- **`kiwano providers reset-circuit`**, the `reset_provider_circuit` app command
  and the **Reset breaker** button in the provider dialog's Advanced section.
  There is no longer anything to reset.
- **The `kiwano_circuit_open` and `kiwano_auth_failed` metrics**, and the
  `auth_failed` gateway event the tray and notification list reacted to.

Billing limits are untouched: a provider over its limit is still not a
candidate, and an agent over its own limit is still refused.

## [0.4.11] - 2026-11-03

**The version where a provider's page knows what it is spending.** Command
Code's rolling five-hour and weekly windows are queried like any other plan's,
and the provider's own page shows every window — percentage, the amount spent
against its cap, and when it resets — instead of leaving that to the list's one
ring. A chevron at the end of a row opens that page in one click, because a
double-click is a gesture nobody discovers from a tooltip.

The Models catalog leads with the providers already added, whichever column is
sorting. And two layout defects are gone: the agent strip no longer grows past
the header in Japanese, and a session names its agent ("Hello") instead of
wrapping the raw id over two lines.

### Added

- **A plan query for Command Code**, and the plan windows on the provider's
  page. `GET /alpha/billing/credits` reports a rolling five-hour and a weekly
  window with the amounts spent and left; the month is a credit balance and is
  shown as one, because the endpoint has no monthly usage route.
- **A chevron at the row's end** opens the provider's page in one click, with
  its own "Open details" label — the double-click still works.
- **The Models catalog leads with your providers**, under every sort.

### Fixed

- **The agent strip no longer overflows the header.** Its scrollbar (always
  shown with a mouse on macOS) made it taller than the 44px bar and painted over
  the column headings; the fixes are a fixed height, a hidden bar, a "+" outside
  the scrolling box, and a counts sentence that yields its width first.
- **A session shows its agent's name, on one line.** `hello-92fc46` now reads
  "Hello", with the id in the tooltip and a wider column — a custom id has no
  length bound, so that one cell truncates.

## [0.4.10] - 2026-11-03

**The version where a correct answer stops reading as a broken one.** The
gateway forwarded your client's `accept-encoding` to the provider and then tried
to parse the compressed reply as JSON — a 502 whose message pointed at the
gateway and whose cause looked like the vendor. The header is no longer
forwarded; the transport negotiates its own and decodes it, so what the
converters and the meter read is the document that was sent. Streaming was
never affected, which is why the failures only showed up on the retries.

### Fixed

- **A compressed upstream answer no longer reads as a broken one.** The client's
  `accept-encoding` was forwarded as-is, so a provider was free to answer a
  non-streaming request with Brotli — bytes the gateway then tried to parse as
  JSON, reporting `upstream body is not JSON` and a 502 that looked like the
  vendor's fault. The header is no longer forwarded: the transport negotiates
  its own encoding and decodes it, so the converters and the meter see the
  document the provider meant to send. Streaming answers were unaffected (SSE is
  not compressed), which is why only the non-streaming retries failed.

## [0.4.9] - 2026-11-02

**The version where a reseller's event stream is no longer an error.** Some
providers implement only the streaming path: ask for a non-streaming answer and
they send the stream anyway, sometimes labelled `application/json`. Kiwano
buffered it, tried to parse it as one document, and answered 502 — "upstream
body is not JSON" — while the whole answer sat there, one `data:` line at a
time. It is now assembled into the completion it described, and metered from
that rather than recorded as a free request.

Failed conversions also keep what the upstream actually sent. "Not JSON" was
never enough to tell an HTML error page from an empty write, and the row said
nothing else.

### Fixed

- **A provider that answers a non-streaming request with an event stream is no
  longer a 502.** Some resellers implement only the streaming path and ignore
  `stream: false` — and some label the result `application/json`, so the gateway
  buffered it and failed to parse it as one document. The stream is now
  assembled into the completion it described (text, tool calls merged by index,
  the final `finish_reason` and usage), and metered from that document rather
  than recorded as zero tokens. An empty `200` is reported as what it is — an
  upstream failure — instead of a JSON parse error, and a failed conversion now
  keeps the upstream's body and headers on the log row, which is the evidence
  the old message never carried.

## [0.4.8] - 2026-11-02

**The version where the two charts finally show the same week.** A provider
row's 7-day trend and the Dashboard's "Last 7 days" bars were drawing different
weeks: one bucketed by UTC date, the other by your local days, one a rolling
168 hours and the other today plus six, and empty days were missing from the
line entirely. They now read one series, so the row you click through from and
the chart you land on cannot disagree.

This release also carries 0.4.7's crash fix: a JWT inside a prompt used to
panic the credential scrubber and take the gateway down with it.

### Fixed

- **The Apps row's 7-day trend now shows the same days as the Dashboard's.**
  It was bucketed by UTC date while the Dashboard uses the user's local days, so
  every point sat eight hours off (a token spent at 01:00 local counted under
  the previous day); it covered a rolling 168 hours rather than today plus six
  local days; and days with no traffic were dropped instead of drawn as zero, so
  a line could join Friday to Sunday and hide a silent Saturday. Both now read
  one series: seven local days, zero-filled.

## [0.4.7] - 2026-11-02 — withdrawn

Tagged, then withdrawn before it was published: the release workflow was
cancelled and both the draft and the tag are gone. Its fix ships in 0.4.8, and
the section stays here so the version number does not appear to have been
skipped in the history.

**The version where a JWT in a prompt could take the gateway down.** The
credential scrubber that runs before a request body is stored found a JWT's
first segment, then found the payload inside it as a second match — and
rewrote the two in an order that sliced a range backwards. The daemon panicked
on the log path, the admin plane went with it, and the app could only report
that it could not read the screen. Fixed, with the overlap merged into the one
credential it always was.

## [0.4.6] - 2026-11-02

**The version where a gateway-only session still says how long it was.**
Chat-shaped clients resend their history on every request, so Kiwano now counts
turns from that traffic instead of leaving the Sessions column blank whenever
no transcript was imported. A session id wrapped in JSON is unwrapped too,
instead of turning one conversation into a thousand one-request rows.

This is also the release where a provider can be let back in by hand. A breaker
that opened on failures used to stay open until its timeout, even after the key
was replaced or the proxy fixed. **Reset breaker** in the edit dialog — or
`kiwano providers reset-circuit <ID>` — closes it now and says which agents were
being held back.

### Added

- **A provider's circuit breaker can be reset by hand.** Four consecutive
  failures close a provider to an agent for a minute, and neither a replaced key
  nor a fixed proxy clears that: the breaker has no idea anything changed, and
  the timeout is the only way out — invisible from the UI. **Reset breaker** in
  the provider dialog's Advanced section, or `kiwano providers reset-circuit
  <ID>`, closes every breaker the provider holds and names the agents that were
  actually being held back. It changes nothing about the provider, so it is not
  part of the save: it takes effect immediately. A reset also forgets the 401
  body kept for replay, so a key you just swapped is not still reported as
  invalid.

- **A session's turn count now comes from the traffic too.** The Sessions list
  used to show `—` for every conversation only the gateway saw, because turns
  were read from the agent's own transcript files and nowhere else. Chat-shaped
  clients resend the whole history on every request, so the gateway counts the
  assistant messages in each request body and reports the session's maximum —
  one number, read from bytes the capture cap never shortened. A Responses-shaped
  request still carries no count, and neither do rows written before this
  version, so those read `—` rather than a zero.

### Fixed

- **A session marker that is a JSON blob no longer fragments a conversation.**
  Clients that wrap their session id in `metadata.user_id` — CodeRex, and Claude
  Code without its session header — had the whole blob used as the id, so each
  request became a session of its own (over a thousand rows on one machine,
  many of them a literal `"unknown"`). The blob is now unwrapped to the id it
  carries, and placeholder values (`unknown`, `none`, `null`, `undefined`,
  `n/a`) are treated as "no session stated" at every tier, header and body, so
  the request falls through to the derived conversation fingerprint instead.

## [0.4.5] - 2026-11-01

**The version where a provider has a page of its own.** The Apps list is an
index: one row per provider, sized for comparing a fleet. Everything a reader
wants *next* — which agents this provider serves and where it sits in each of
their queues, what its keys and transport are, what it has carried lately — had
nowhere to live. Double-clicking a row (or pressing Enter on it) opens it.

A request opened from that page keeps the page in its breadcrumb: Apps ›
DeepSeek › Log #4, not Dashboard › Log #4. A breadcrumb says how the reader got
here, and the second of those is a trail nobody walked.

### Added

- **A provider has a page of its own.** Double-clicking a row on the Apps page
  (or pressing Enter on it) opens `#providers/one/<id>`: who it is, its four
  figures at a glance, every agent that has it bound with its place in that
  queue, its key pool and transport settings, and its most recent requests —
  each linking through to the request log. The list stays the index; the page is
  the subject. Read-only on purpose: edit, park and delete stay on the row,
  where a double-clicking habit cannot land on them.

## [0.4.4] - 2026-11-01

**The version where a provider can go through its own proxy.** Some vendors are
only reachable through a tunnel, and the gateway had exactly one transport for
every upstream — so reaching one of them meant proxying the whole process, which
takes every other provider down with it whenever the tunnel is. A provider now
carries its own proxy: the one that names it goes through it, everything else
keeps the direct route, and a proxy that fails fails only its own provider.

Set it in the provider dialog's Advanced section, or with
`kiwano providers edit <id> --proxy http://127.0.0.1:1087` — and `--no-proxy`
puts it back on the direct route. The health prober asks through the same
transport, so a provider behind a tunnel is not reported "down" because the
prober went direct.

This is also the release where a failed request says why. The log line used to
end at "error sending request", which is the same sentence for a blocked host, a
refused connection, a TLS failure and a dead proxy — the one case where the
reason matters was the one case it was missing.

### Added

- **A provider can be given its own HTTP(S) proxy.** A vendor that is only
  reachable through a tunnel says nothing about the others, so the setting is
  per provider rather than per gateway: the one that names a proxy goes through
  it, everything else keeps the direct route, and a proxy that is down takes
  down only its own provider. Set it in the provider dialog's Advanced section
  or with `kiwano providers edit <id> --proxy URL` (`--no-proxy` clears it).
  The health prober uses the same transport, so a provider behind a proxy is
  not reported "down" because the prober went direct.

### Fixed

- **A failed upstream request now names its cause.** The log line said only
  "error sending request", which is the same sentence for a blocked host, a
  refused connection, a TLS failure and a dead proxy — so the one case where
  the reason matters was the one case it was missing. The source chain is
  appended now.

## [0.4.3] - 2026-11-01

**The version where an agent's route has a picture.** An agent tab could only be
read as a table — one row per candidate, every fact in its own column. That is
the right shape for editing and the wrong one for seeing, because what the tab
is about is a *route*: this agent, through the gateway, to these providers, in
this order. The switch beside the agent's settings draws exactly that, and the
table is still one click away.

The picture is not a simplification of the table. Each candidate carries the
same four facts the columns carry — its place in the queue, its usage against
its quota, its prompt-cache share, and its status verdict — on a second line
under its name. The wire to the provider actually serving this agent is drawn in
the brand colour with a soft halo, and it brightens for a moment when that
provider's own counters move: a request just went through.

It is also not read-only. The three priority moves (pin, up, down) and the
latency test appear on hover, in the same order and under the same rules as the
table's own controls.

### Added

- **An agent's route can be read as a picture.** The Apps page's agent tabs
  gained a switch beside the agent's settings — table or graph. The graph puts
  the agent on the left, the gateway in the middle with the strategy's name
  under it, and the candidates stacked in priority order; each carries the fact
  its own strategy is about (rank, weight, or the time window it owns) plus the
  four figures the table's columns carry. Reordering and the latency test live
  on each candidate's hover. A candidate whose provider row is gone is skipped,
  and the rank numbers keep their stored order, so a gap in the numbering means
  a binding this screen cannot draw.
- **The theme has a System option, and it keeps following the OS.** Dark and
  light are still there; System resolves from the operating system's appearance
  and re-resolves when that changes while the window is open — the native window
  chrome included, which is told to follow rather than pinned to whatever the OS
  happened to be at launch. The *choice* is what gets stored and cached for the
  first paint, never the colour it resolved to: caching "dark" because the
  laptop was dark at that moment would leave the app dark after the OS went
  light.

## [0.4.2] - 2026-10-30

**The version where the gateway stops inventing errors.** Three things it was
answering on its own behalf are now answered as they were asked. A request log
whose body ran to megabytes no longer freezes the window that opens it; a
context-window check against a provider that has no such endpoint gets an
estimate instead of a 502; and a breaker that opened because an upstream kept
refusing the key replays that refusal — the vendor's own "invalid key" — instead
of a 503 of the gateway's own making that read to every agent as "busy, retry".

That last one is the one worth reading. One dead command-code key produced 149
identical `circuit_open` rows in nine hours, because 503 means *try again* to
every client that understands HTTP. The breaker was right to stop sending; it
was wrong to explain itself. Nothing about the breaker's job changed.

### Fixed

- **Opening a large request's detail no longer hangs the window.** Bodies are
  stored uncapped, and the detail page rendered the whole capture into a
  `<pre>` — a multi-megabyte body is a layout the webview has to do on its main
  thread, so the whole app stopped answering while it did. The page now renders
  at most the first 256 KB of each body, expands in place on request, and Copy
  still carries the whole capture.
- **`POST /v1/messages/count_tokens` against a conversion upstream gets an
  answer, not a 502.** Claude Code calls it before every request to size its
  context window, and an OpenAI-only provider has no such endpoint to forward
  to. The gateway now estimates — text at roughly four characters per token,
  each image at 1500 — and answers in Anthropic's shape. The error direction is
  deliberate: over-counting compacts a turn early; under-counting runs out of
  window mid-turn. Nothing is metered for it.
- **A provider whose key is refused now says so, instead of "circuit open".**
  The breaker opens after two 401s — correctly, it stops asking an upstream
  whose key is dead — but it used to answer every request in the meantime with
  a 503 of its own making. An agent reads 503 as "busy, retry", so it retried
  for nine hours and left 149 identical rows in the log. The 401 the upstream
  gave is now kept and replayed: the client sees the vendor's own "invalid key"
  and stops. The breaker still withholds the request; only the answer changed.

## [0.4.1] - 2026-10-30

**The version where upgrading no longer blanks the app.** 0.4.0 introduced a
race in the gateway's orderly stop: it asked `/shutdown`, and the app spawned
the replacement as soon as the outgoing gateway's admin socket closed — seconds
before that process was actually gone, because a SQLite checkpoint still had to
run. The replacement binds the same socket; the outgoing one then finished
stopping and removed *the name*, which by then belonged to its successor. The
data plane kept working and the app's every screen read "Couldn't read this
screen's data" until a restart.

The stop now removes the socket file only when nothing answers on it, so a
gateway that outlives its replacement leaves the replacement's socket alone. A
test drives exactly that sequence, and fails if the check is removed.

If you are already on 0.4.0 and the app shows nothing, quit it, delete
`~/.kiwano/admin.sock`, and reopen — the updater's own signature is unaffected,
so 0.4.1 arrives the usual way.

**The version signed by the LLC.** The Apple Developer membership moved from a
personal account to LightConsen LLC, and the macOS builds are now signed
`Developer ID Application: LightConsen LLC (7WT4583592)` and notarized under
it — Gatekeeper and Login Items show the company instead of a person. The Team
ID did not change with the conversion, so nothing in the pipeline had to learn
a new value: the identity string is parsed for it, and the verification steps
pinned the new certificate the moment it was swapped in. The first launch after
this update adds the login item again, because macOS attributes it by code
signature — one extra "Background Items Added" notice, once.

Nothing you run changes: the updater's own signature is minisign, unrelated to
the Apple certificate, so installs update over this release as they always have.

### Fixed

- **The request log's rows are one line tall, whatever the ids are.** An agent
  id, a provider id and a model id have no upper bound, and the table sized
  its columns to its content: those three wrapped at a hyphen, so no two rows
  matched in height and the list read as ragged. The table is now `table-fixed`
  with a stated width per column, the three id columns ellipsize, and the full
  value is on each cell's title.

### Changed

- **The Dashboard's usage trend is columns, and only columns.** The grid layout
  is gone, along with the Bars/Grid switch that summoned it: the card now has
  one switch, the metric, and the columns it always drew. The cost series it
  gained keeps its readout in real money (`¥1,240`, not the axis' `1k`).

## [0.3.13] - 2026-10-29

**The version where Kiwano is GPL-3.0-or-later again.** It moved to Apache-2.0
in 0.2.13, and this reverses that. Published releases keep the licence they
shipped with — 0.2.13 through 0.3.12 stay Apache-2.0, and 0.2.12 and earlier
stay GPL-3.0-or-later — because a licence already granted cannot be taken back.
The copyright is the maintainer's alone, and the vendored cc-switch (MIT) and
Lucide (ISC/MIT) code combines with either licence. `NOTICE`, which existed for
Apache-2.0 §4(d), is gone; the third-party attributions it pointed at remain in
`THIRD-PARTY-NOTICES`. Every place that names the licence — the Cargo
workspace, the app manifest, `README`, `CONTRIBUTING`, the site's pages and
their footers — says GPL-3.0-or-later from here.

### Changed

- **The project is GPL-3.0-or-later from this version on.** See the section
  above.

## [0.3.12] - 2026-10-24

**The version where the updater stops failing its own signature check.** The
download mirror reuses one object path per platform across releases, and the
edge cached those bytes for four hours because the workflow set
`cache-control` as S3 *user* metadata, which nothing reads — so a fresh
manifest could be answered with the previous release's installer and fail
verification until a retry reached a cold edge. Each manifest URL now carries
`?v=<version>`, giving every release its own cache key — the guard that does
not depend on the edge's TTL. The uploads also set the real cache header
instead of S3 user metadata (the edge still applies its own lifetime to the
large artifacts).

### Fixed

- **An update no longer fails signature verification on a stale mirror
  edge.** See the section above.

## [0.3.11] - 2026-10-24

**The version where the audit trail gets a page of its own.** A request log's
full record — redacted headers, both bodies, the credential finding — was a
dialog over the table it came from. It opens `#dashboard/log/<id>` now, the
same shape a session's page has: a breadcrumb back, the record, and a Copy
button. The table's rows hand the navigation to the Dashboard, so the address
is the record and a refresh or a back/forward trip stays on it; the credential
banner's deep link lands on the same page. The session breadcrumb's Dashboard
root also takes the pointer cursor it was always a button for.

The Models list could scroll the whole window with it: a screen-reader-only
label inside the tag chip was positioned against the document, so rows below
the fold made the document taller than the viewport and carried the top bar
and the status bar off-screen. The labels are contained by their chips now,
and the shell is pinned to the viewport, so only the content scrolls. The
"n added" note also reads before the Add button instead of after it, and the
turn-off confirmation shows the seconds its second click has left before it
reverts.

### Added

- **A request log has its own page.** See the section above, and the countdown
  on the turn-off confirmation.

### Fixed

- **The Models list no longer scrolls the window shell.** The header and the
  status bar stay put; only the list scrolls.
- **README states Apache-2.0**, the licence the repository, the badge and
  `LICENSE` already carried.

## [0.3.10] - 2026-10-24

**The version where turning a takeover off and on again leaves the agent
working.** A round trip has two halves, and each used to break the next one: the
restore writes back the config captured at takeover time, which for a direct
Codex setup carries its own key and no `auth.json` (the file did not exist) — and
the next takeover only read `auth.json`, so it imported no provider and left the
agent pointed at a gateway with no route (503). And the base URL a direct Codex
config carries ends in `/v1`, while a stored provider must not: the import kept
the version root and every request went to `/v1/v1/responses`.

Codex's credential reader now falls back to the active provider table's
`experimental_bearer_token` when `auth.json` has none, drops the version root the
same way the Cline reader does, and refuses a gateway placeholder as an upstream
credential. The import then reuses the provider it already has instead of
creating a second one, and the agent comes back routed.

### Fixed

- **A Codex takeover restored and re-taken keeps its route.** See the section
  above.

## [0.3.9] - 2026-10-24

### Added

- **An OpenAI-only client can use an Anthropic-only upstream.** Chat Completions
  and Responses requests are converted to `/v1/messages` and back — the
  Responses leg through the Chat converters — so clients that cannot speak
  Anthropic itself (Cline, Aider, Continue, Droid, Codex) reach `api.anthropic.com`
  and the resellers that expose only that surface. Usage is metered from the
  side that reports it, and what the Anthropic wire cannot express (JSON
  structured output, `n > 1`, logprobs, audio/file parts) is refused with the
  reason rather than silently degraded.

### Fixed

- **A conversion aimed at a registered endpoint authenticates as that
  endpoint.** A model-aware conversion into a provider's secondary endpoint used
  to keep the provider's primary protocol when building headers, so an
  Anthropic-primary provider's OpenAI endpoint was sent `x-api-key` instead of a
  bearer token (and the reverse). The attempt now carries the protocol the
  endpoint speaks.

## [0.3.8] - 2026-10-24

**The version where one vendor can be two providers.** A second seat, a work
account beside a personal one, a cheap key for batch work next to the one an
agent uses — these are the same vendor on the shelf, and the shelf offered one
Add and then a badge. The second one had to be typed in by hand, endpoints and
all.

Add now stays on the row and says how many providers the entry is already
behind (`Add (2 added)`); the add dialog prefills the name with a suffix — the
first `DeepSeek`, the second `DeepSeek 2` — because in the Providers list the
name is what tells two rows apart. The detail dialog behaves the same way.

The Protocol column is gone from the table. An entry's protocol is fixed by the
catalog and its endpoints are named in the detail dialog; a pair of chips
repeated on every row took width from the columns where providers actually
differ.

### Added

- **A provider can be added more than once from Models.** The count beside Add
  is the number of local providers behind the entry, and a provider serving
  both protocols is counted once.

### Changed

- **The Models table no longer has a Protocol column.**

## [0.3.7] - 2026-10-23

**The version where the price is the one the provider actually charged.** Three
small fixes from a day of using a real plan, all of them the same shape: a
number or a name that was read one step too far from what it meant.

A price is looked up by reducing a model name to its canonical id — and for a
provider that publishes its rows under the namespaced id it forwards
(`deepseek/deepseek-v4.1-flash`), that reduction missed the provider's own row
and landed on **another provider's** row for the same model. Command Code bills
in dollars; its requests were being recorded in yuan, at a rate nobody had
published for it. The name the client sent is now tried before any reduction.

A subscription with no declared ceiling has nothing to ring against, so its
usage cell falls back to the spend figures — and that fallback was labelled
PAYG. It now says how the provider bills: a plan reads as a plan whether or not
you gave it a limit to measure.

And the add dialog's "Bind to agents after saving" offered every agent Kiwano
knows, including the ones that are not turned on — a provider bound to one of
those is a route to nowhere. It offers the agents whose takeover is enabled,
plus your own, which have no switch to consult.

### Fixed

- **A model id a provider publishes with its namespace resolves to that
  provider's own price.** See the section above.
- **A plan provider with no measurable quota is no longer labelled PAYG.**
- **The add dialog binds to agents that are turned on.** See above.

## [0.3.6] - 2026-10-22

**The version where one provider can have two faces.** Some vendors split their
catalogue by surface rather than by protocol: Command Code serves `claude-*` only
on its Anthropic endpoint and every open model — DeepSeek, GLM, Kimi, MiniMax —
only on its OpenAI one. Adding it from the shelf declared both endpoints, and the
gateway sent every request by the inbound protocol alone, so Claude Code could
reach the Claude models and nothing else.

The catalogue now says which models each endpoint serves (the Hub entry declares
it per model), and the route table carries those sets: a model the inbound
endpoint does not serve, and another one does, is routed there — natively when
that is the same protocol, through the Anthropic → OpenAI conversion when it is
not. Providers whose entries say nothing resolve exactly as before, so this is
additive rather than a change in behaviour.

Two blockers on the same path are fixed with it. Catalog OpenAI endpoints carry
their version segment (`…/provider/v1`) while the gateway's client path already
starts with `/v1`, so storing one whole composed `…/v1/v1/…` — a 404 on every
versioned endpoint, OpenRouter included. Endpoints are now stored as the origin
plus the prefix the composer expects. And Command Code's Anthropic endpoint
rejects the `role: "system"` entries Claude Code sends for its environment
blocks; a provider-scoped compat rule rewrites them, which is what the local
proxy in front of that endpoint had to do by hand.

### Added

- **An endpoint is chosen by the model, when the catalogue splits its models
  across endpoints.** See the section above.

### Fixed

- **A provider endpoint is stored the way the gateway composes it.** A catalog
  endpoint ending in `/v1` no longer produces a doubled segment (and a 404) once
  added; the provider form, the edit path and the cc-switch importer share one
  rule.
- **Command Code's Anthropic endpoint accepts Claude Code's system blocks.** They
  arrive as `role: "system"` inside `messages[]`, which that endpoint answers
  with a 400; they are sent as user turns now, scoped to that endpoint.

## [0.3.5] - 2026-10-20

**The version where the dashboard shows you which days you actually worked.** The
trend chart answered "how much, over time"; a bar of zero was easy to miss, so a
month of light use read like a month of none.

The Activity card now draws those same buckets as a grid of cells — colour depth
by volume, gray for a bucket that had nothing in it — with a switch beside the
existing one for the metric: requests, tokens or cost. The two layouts read the
same data, so switching changes how it is drawn and nothing else. One cell is an
hour for "today", a day for 7d/30d, and a week once a history is long enough to
be summed that way; the caption says which, because it changes with the window.

Two states a colour ramp would report wrongly are drawn apart: an empty bucket is
a hole in the card rather than the faintest shade, and an hour that has not
happened yet is its own state rather than "no activity". The intensity steps are
the terciles of the window's own non-zero buckets, so a light user and a heavy
one both get a readable range, and the legend names and counts every step.

The trend's own points gained the day they cover and what they cost, converted to
the display currency the same way the headline is — so the grid's cells add up to
the figure above them instead of approximating it.

Also in this release, from the days before it: the landing page's privacy claims
became a **Trust** section with the four commands that check them, and the README
carries the same checks.

### Added

- **An activity grid on the Dashboard, switchable with the trend chart.** One cell
  per bucket; see the section above for what a bucket is in each window.

## [0.3.4] - 2026-10-13

**The version where the price followed what the reply said.** Both fixes here are
the same shape: a number computed from a name, or a window, that did not mean what
we took it to mean.

A cache write has two windows, and the vendors that sell both price them apart —
Anthropic charges 1.25× input for five minutes and 2× for an hour, Kimi publishes
¥20 against ¥40. A price row carried one write rate, so an hour-long write was
billed as a short one, and on a row that stated no write rate at all it was billed
as nothing. A row states both now, and the Hub's table carries them. And a coding
plan's client asks for the plan's own name — `kimi-for-coding`, or a relay's
`moonshot-kimi-k3` — which no price table carries, because the vendor's API does
not sell it under that name. The reply names the model that answered, so that is
the name that gets priced.

### Added

- **A cache write is billed by the window it used.** Vendors price the two
  cache-entry TTLs differently — Anthropic charges 1.25× input for five minutes
  and 2× for an hour, and Kimi publishes ¥20 against ¥40 — and we carried one
  write rate, so the hour-long writes were billed as if they were short ones (and,
  for a table that states neither, at nothing at all). A price row can now carry
  `cache_creation_1h` beside `cache_creation`, and the hourly slice of a request's
  write bucket is billed at it.

  The split is a **slice, not a fifth bucket**: `cache_creation_tokens` still
  holds the whole bucket, so every stored column, aggregate and screen means what
  it always did, and the two counts are priced apart only where the cost is
  computed. A row that states one write rate bills both windows at it — the
  fallback is the row's own number, never a multiplier read off the input rate,
  which would be importing one vendor's published factor into every other's row.

  Rates reach the table from the Hub (`models.json`) and from what you declare for
  your own provider: `kiwano providers price --cache-creation-1h`, or the new
  "Cache write, 1h" box in the add/edit form. There it is the one rate that may be
  left **blank** rather than defaulting to zero: blank says "my vendor charges one
  write rate", and zero would say an hour-long write is free.

### Fixed

- **A plan's own model name is priced by the model the reply named.** A coding
  plan's client asks for the plan's name — `kimi-for-coding`, or a relay's
  `moonshot-kimi-k3` — and no price table carries those, because the vendor's API
  does not sell them under that name. The reply names the model that answered, so
  a call whose *asked* name has no price is now costed at the **served** one. The
  ledger still records what was asked for: the served name is a pricing fact, not
  the request's name.

  This is how both other local gateways do it (one of them makes "request model or
  response model" a per-app setting), and it is the general answer to the whole
  class — not just Kimi. An asked name that *does* resolve keeps its own price: the
  ladder tries the ask first.

## [0.3.3] - 2026-10-13

**The version where the session list became a management surface.** Three fixes
that a day of using the session page found, and one rule about what a release
build should show.

A long session keeps both ends of its calls and says how many it left out, each
call carries when it happened, and both ledgers show their own token count — the
three things the page's own layout was promising and the data could not keep.
And the list itself: in a build people use, it shows the agents this install has
taken over, because a session belongs to an agent and an agent nobody has taken
over is not being managed here. Developing is the exception, and a fresh install
is unaffected.

### Added

- **A long session's calls are kept at both ends, with the gap counted.** The list
  kept the first hundred, which answered "how did this start" for a session that
  made six thousand calls and nothing else — the two things a reader asks of a
  long one are how it started and what it ended up doing. The row now holds a head
  and a tail, and where nothing is held it **says so** (`5,733 calls not kept`)
  rather than leaving a jump in the numbering. A session that fits keeps every
  call exactly once.

  Each call also carries **when** it happened, from the record's own timestamp —
  a chronology without a clock is half of one — and the app's table shows it. The
  files' side of the token count is on the wire too: the merged fields are the
  gateway's for a session both ledgers know, so "what the files recorded" showed
  no tokens at all until now.

### Changed

- **In a release build the session list shows the agents you have taken over.**
  A session belongs to an agent, and an agent nobody has taken over is not being
  managed by anything here — so the list is a management view, and it shows what
  is managed. **Developing is the exception**: `vite dev` and `tauri dev` show
  everything the machine's files hold, which is the whole point of the fixtures,
  and a fresh install is unaffected because a machine with no takeovers sends no
  set at all.

  The narrowing happens **in the gateway**, not in the app: the list is paged, so
  a client that filtered its own page would show ten rows under a pager counting
  fifty. `GET /api/sessions` takes `agents=a,b` for that, and an **empty set means
  none** rather than "no filter" — the two are different answers and the app sends
  the first one. `kiwano sessions --agent X` is that same parameter with one value
  in it: one spelling for "which agents", where there used to be a single-agent one
  beside it.

  The empty state says which empty it is. "Nothing in this window" and "nothing for
  the agents you manage" look identical and mean opposite things, and the second is
  what a reader sees after taking an agent over if it did not work.


## [0.3.2] - 2026-10-12

**The version where a session became the unit.** 0.3.1 answered "who paid" for a
request. This one answers it for the thing a person actually thinks in: a
conversation. A session now has a name (the agent's own, where its file carries
one), a last-active time, a page of its own — reachable by link, with a
breadcrumb back — and the list of what it did, call by call.

Getting there meant reading the files properly, and two real runs over a live
`~/.claude` showed why that matters: the reader was missing every **subagent**
transcript (21% of the usage on this machine) and keying a session by an id its
own file can change underneath it. Both are fixed, and the second is why the
list no longer shows a conversation as several fragments.

### Fixed

- **A Claude Code session is imported whole.** Two things were being dropped, and
  both were found by running the import over a real `~/.claude` rather than over
  fixtures.

  **Subagent transcripts.** Claude Code writes one transcript per spawned agent
  under `<session>/subagents/agent-*.jsonl`, and their tokens are the session's
  own — on the machine this was found on, **30,988 usage rows, 21% of the total**,
  and 7 sessions that had spend but no session row at all. They are now read into
  the session they belong to: not as sessions of their own (a spawned agent is a
  turn of a conversation, not a conversation), and counted in the session's
  tokens, turns and tools.

  **The session's identity.** A transcript holds records from several
  `sessionId`s once its conversation has been compacted or resumed — the file
  keeps the name it was created with — and the import took its identity from
  whatever id the records happened to carry. A session's rows could therefore land
  under different ids between imports, which left seven phantom sessions behind on
  that same machine, each a fragment of a conversation already listed elsewhere.
  One file is now one session, named by its file.

  Nothing changes for a transcript whose ids already agree with its name (91 of
  92 here, and the import key is byte-identical for them). A file that disagrees
  re-imports under its corrected id; if a machine imported such a file with an
  earlier version, delete that machine's imported rows and re-import, or its
  spend appears in two places.

### Added

- **A session's page lists the calls it made, not just the tools it used.** The
  counts (`Bash ×976`) say how often a tool ran; the list says what it ran *on* —
  one line each, in order: the command for a shell call, the path for a read or
  an edit, the description for a spawned agent.

  The summary comes from the call's own arguments, and the rule is deliberately
  thin: a few per-tool keys where the tool has an obvious "what", and the first
  string argument otherwise — which is what makes it work for the MCP tools and
  for whatever the vendor adds next, without a table to keep current. The
  arguments themselves are never stored, only the one-line summary, the same
  choice the transcripts' message bodies get.

  The calls are a **table, ten to a page**, with the call's position in the
  session as its first column — where in the work something happened is what a
  chronology has that a count cannot say. The page control is the request-log
  card's, extracted so the two cannot drift apart (its labels moved into
  `common`, where a control belonging to no screen in particular keeps its words).

  Capped at 100 calls per session, because one session on this machine made
  **1,817** of them: the counts above the list are the ledger, and the list is a
  chronology of it. Skills stay out of it — they are counted separately, and
  listing them here too would be the double count that split exists to prevent.

- **A session has its own page.** The sessions list can only show a row's worth
  of one, and the parts that did not fit — the tools it reached for, its skills,
  all four token buckets, the machine — are the parts worth reading. Opening a
  row now replaces the Dashboard with that session's page, reached by
  `#dashboard/session/<id>` (so it survives a refresh and can be linked), with a
  breadcrumb back to the Dashboard — which returns to the Sessions tab it was
  opened from, not to the top.

  The page exists mostly to say **which ledger each number came from**, which a
  single merged row cannot: "what the gateway saw" (requests, tokens, cost) sits
  beside "what the agent's files recorded" (project, machine, span, turns).
  Nothing is added across the two, a side that never saw the session reads `—`
  rather than `0` — including its cost, because the files carry tokens and not
  money — and money stays in the currency it was spent in, unconverted. Tools and
  skills are ordered by use, capped at ten, and the page says how many it left
  out rather than quietly ending.

  Sessions are read by id (`GET /api/sessions/{id}`, `null` for an id neither
  ledger has), so the page works from a cold start rather than depending on a row
  a previous screen happened to hold.

- **The session table fits the window it actually has.** The window's minimum is
  900×600, which leaves the card about 860px for nine columns — and the table
  sized itself to its content, so the right-hand columns went past the card's
  edge, where the overflow is **cut** rather than scrollable. Every column now
  carries a width, taken from measuring the widest value it really holds in a
  browser at that size (`deepseek-harness` for an agent id, `999k / 999k` for a
  token pair, `$2.5 + ¥7.25 (+3 unpriced)` for a two-currency cost), and the four
  that can be longer than their column — title, project, agent, cost — wrap
  instead of ellipsising. Nothing in the list is truncated: a value that is cut
  is a different value, and a taller row is cheaper than a wrong one. The session
  id moved to the row's tooltip, since it was the one field nobody scans for and
  the click already leads to that session's logs.

- **The session list is paged.** `all` is a legitimate window and `kiwano history
  import` can put years of conversations in the ledger, so the view had no bound
  at either end: one response, one scroll. It now answers a page with the total
  beside it, exactly as the request log does — the two views share a card, and a
  reader who has learned one pager has learned the other. `GET /api/sessions`
  takes `page` and `page_size` (default 50, capped at 500), `kiwano sessions`
  walks the pages so its table and its `--json` stay complete, and the app pages
  ten at a time with the count over the whole list rather than the page.

### Changed

- **A session is in the window if it was *active* in it, not if it started
  there.** The list is ordered by last activity and now shows that figure in its
  own column — but the `--days` filter (and the app's window) bounded the session
  by where it *began*, so a conversation started ten days ago and worked on
  yesterday was missing from a seven-day list. The traffic half of the same view
  already answered the activity question (any request inside the window counts),
  which made one list measure two different things. Strictly a widening:
  `ended_at >= started_at` always, so nothing that used to appear disappears.

- **`kiwano sessions` shows when a session was last active, not its span.** The
  `SPAN` column carried two timestamps (`20:41 → 21:30`) for a list that is
  ordered by recency and read for recency — the figure a reader is after was one
  of the two, and the other cost the width a title now needs. The column is
  `LAST` and holds that one. The start of the span is still in `--json`; the
  column does not carry both, because a recency list is not a timeline.

### Added

- **A session says what it was about: `TITLE`.** A list of spans, counters and
  session ids is not something anyone can navigate — the one thing a reader scans
  for was missing, and it was already in the file being read.

  The reader prefers the better source: Claude Code writes its own name for the
  conversation (`ai-title`, rewritten as the session develops, so the last one is
  the settled name), and a file with none of those falls back to the opening user
  message — which is where Codex's sessions get theirs, since a rollout carries
  no title record at all. A session only the gateway saw has no title: there is
  no file to ask.

  It is a **label, not the conversation**. The reader collapses it to one line
  (an opening message is routinely several paragraphs), bounds it at 120
  characters, and **drops** a title that trips the same credential detector the
  gateway runs on outbound traffic — so a session that begins with a key pasted
  into it still imports, just without a title. The column appears in
  `kiwano sessions` and as the leading column of the app's session view.

## [0.3.1] - 2026-10-12

**The version that answers "who paid".** Every change here is one question asked
from a different side: which client key, which account, which conversation,
which machine. The gateway had been metering requests all along, and the answers
stopped one level short of being usable — the ledger knew the provider but not
the key, the report knew the agent but not the machine, and a fresh install knew
nothing at all because it had not routed anything yet.

So: the app reads the agents' own history (`kiwano history import`), each row
says which machine it came from, a provider's key pool reports what each entry
spent and keeps a conversation on one of them, every forwarded response carries
the attribution as headers, and the Dashboard's request card grew a second view
that puts the gateway's traffic and the files' history side by side. Beside
them, the guardrails a cross-machine install needs: client keys that carry their
own ceilings and allowlists, and a model allowlist that can name a family rather
than expiring.

### Added

- **Sessions in the desktop app: the Dashboard's request card has two views.**
  `kiwano sessions` has been merging the gateway's traffic with the agents' own
  files for a while; the app had no way to read it, and a fifth navigation entry
  would have been a different product shape. Instead the card at the foot of the
  Dashboard now switches between **Logs** and **Sessions** — the audit trail it
  has always been, and the same machine's conversations beside it.

  Both views answer the page's agent filter. The sessions view follows the
  Dashboard's **own window selector**, measured over the same local calendar days
  those figures are (a new `since` bound on the sessions read, so the two panels
  cannot disagree at the day boundary), and it says plainly that the *provider*
  filter does not apply to a conversation rather than looking like it does. The
  two ledgers are kept apart in the table exactly as in the CLI: a dash where a
  side never saw the session, and money per currency, never converted.

  Clicking a session narrows the Logs view to that conversation — which is the
  filter the log screen has always accepted and never had a way to set — and a
  chip beside the status tabs is the way back out. A session that came only from
  a file says so instead of showing an empty table that would read as a broken
  filter.

- **The provider form shows what each key of the pool spent.** The desktop app
  could already add and remove a provider's rotating keys; now each one carries
  its own figure, and the provider's own key gets a line of its own — the half of
  the ledger a pool of keys from different accounts exists to tell apart, without
  opening a terminal. Amounts are listed in the currencies they were spent in and
  **never converted** (the Dashboard is the one place that converts), over a
  window the tooltip names, and rows that could not be priced are counted rather
  than folded into a total that would be quietly short.

- **Which account paid: a key pool can be several accounts, and now says so.**
  A provider's rotating keys can belong to different accounts — a work key and
  a personal one, say — and the ledger stopped at the provider, so "how much of
  this bill is mine" had no answer. Each metered request and each request log
  now records **which entry of the pool carried it** (migration v33), and that
  entry is named the way a human named it: its `label`, else `#<id>`, else
  `primary`. `kiwano keys list <ID>` reports what each entry spent — per
  currency, never summed across them — and `kiwano logs show` names the entry
  on the row.

  It is a **frozen display name, not a foreign key**: remove a key next month
  and this month's rows still say who paid, in the words of the day. And it is
  never the key — a label is safe to print, export and log, and a credential is
  not, which is the whole reason the two are different columns.

  The response receipt gains the third header, `X-Kiwano-Account`, beside the
  provider and model: under failover the client can now see not just which
  provider answered but on whose account.

- **Every forwarded response says who served it: `X-Kiwano-Provider` and
  `X-Kiwano-Model`.** Under `failover` or any strategy with a standby queue,
  "this answer — which provider actually served it?" used to be a question
  only the Logs screen could answer afterwards. The receipt headers answer it
  on the response itself, with the same attribution the request is metered
  under, so what the header says is what the ledger records. A request the
  gateway itself refused — a spend ceiling, a client key's policy — carries
  no receipt: nothing served it.

- **A model allowlist can name a family: a trailing `*`.** `clients policy <id>
  --model 'claude-haiku-*'` allows every model whose id starts with that prefix —
  including ones the vendor releases after the list was written, which is the
  difference between a rule and a list that expires. It is the only pattern form
  there is, and a `*` anywhere else is **refused when you write it**: an entry that
  looks like a pattern and matches nothing would be a key that silently refuses
  every model. The 403 names the rule that refused, so "why was I refused" stays
  answerable with patterns in play.

- **Your own rules, written into every agent's instruction file: `kiwano rules user`.**
  A rule you write once — "answer in Chinese", "never commit without asking" — kept in
  this machine's local library and written into `CLAUDE.md` / `AGENTS.md` by
  `kiwano rules apply <agent>`, inside its **own** marker block. The advice
  `kiwano insights` derives has its block too, and the two are independent: removing
  one leaves the other, re-applying one cannot touch the other's lines.
  `rules status` reports both. The library is one set per **machine**, because that
  is what such a rule is; which agents it reaches stays a per-agent decision.

  Your rules do not depend on the insights half: they are written with no findings
  and with rule injection switched off, because that flag is about advice Kiwano
  derived and not about what you wrote.

- **A fresh install's dashboard is not empty: `kiwano history import`.** Kiwano
  only ever knew the traffic that went through it, so the first screen of a new
  install stayed empty until the user happened to route something. The agents
  write their own session files either way — Claude Code's
  `~/.claude/projects/*/*.jsonl`, Codex's `~/.codex/sessions/**/rollout-*.jsonl` —
  and those hold what was spent **before Kiwano existed**, plus a **project**
  dimension the gateway can never observe: it sees requests, not the repository
  they came from. `history import` reads them (the app does it once on first
  launch) and `kiwano sessions` lists what came in, by project, span, turns and
  tools.

  Three rules make it honest. Only what **predates** the gateway is imported —
  everything served since a takeover is already in the ledger, and both agents
  write their files regardless, so importing it would count the same request
  twice; the boundary is each agent's own first metered row. Costs are an
  **estimate** at the general rate for the model, because an imported request has
  no provider to have declared a price — and a machine that has never synced the
  Hub prices nothing rather than guessing (a later re-import fills those in,
  which is safe because the import is idempotent, keyed by a value derived from
  the file). Imported spend appears in the dashboard's money as its own
  "Not via the gateway" bucket, and **not** in the request count: that tile is
  what this gateway routed.

- **Imported rows remember which machine they came from: `MACHINE`.** Two laptops
  can import into one gateway, and a merged ledger needs a way to tell whose rows
  are whose. The import now records a machine **label** — whatever the client
  could find about itself (its hostname, best effort) — on every row it writes
  (`usage.imported_from`, `sessions.imported_from`; migration v32), names it in
  the import report, and `kiwano sessions` shows it in a `MACHINE` column.
  A **label, not an identity**: two machines can share a name, a name can change,
  and a machine that cannot name itself records nothing — shown as `unnamed`,
  the same word a traffic-only row gets because it never came out of a file.

### Added

- **A client key is a credential with limits: `kiwano clients`.** The data plane
  has always had a key per agent (`kw-ag-…`, written into the agent's config by a
  takeover), which is what tells the gateway whose request it is. It is now also
  what tells the gateway **how much that client may spend and what it may use** —
  spend windows (`day` / `weekly` / `monthly` / `yearly` / `all`, in `requests`,
  `wan_tokens` or a currency), a model allowlist, and a provider allowlist, all
  checked before any upstream call. Over a window: **429** with a `Retry-After`
  naming the rest of it. Outside a list: **403**.

  Two keys may name one agent, and each carries its own budget — a laptop and a
  desktop running the same agent, limited separately. `clients rotate` mints a new
  secret while keeping the handle, the policy and the spend already recorded, so
  rotating a leaked key is not a way to clear a ceiling. A read never prints a
  stored key: only `add` and `rotate` show one, once. `clients list` reports when
  each key last carried a request (or `never`), which is what makes revoking one a
  decision rather than a guess.

  This is the guardrail 0.3.0's cross-machine work was missing. Until now the data
  plane's only bound was the network it sat on, and the credential that reached it
  could be used without limit, on any model, through any provider the agent had.

- **The OpenAI family's two wires can be bridged: `providers --openai-wire`.** A
  provider can now say which of the OpenAI family's request shapes it serves —
  `/v1/chat/completions`, `/v1/responses`, or both. With `chat`, an agent's
  `/v1/responses` request (which is what Codex sends) is converted to Chat
  Completions on the way out and the answer converted back, streaming included.

  Until now both paths classified as one protocol and both were passed through
  verbatim, so a chat-only provider answered a Responses request with a 404 of
  its own — a failure the gateway could not explain, because it could not notice.
  `both` is the default and changes nothing, so no existing provider is
  reinterpreted. The reverse direction is refused with a reason rather than
  approximated: a Chat request for a Responses-only provider would have to invent
  an `input`.

### Fixed

- **A ceiling with no reset period ("total") now counts from the moment it was
  set, not from the beginning of time.** Selecting "no reset" stored the absence
  of a window, and the reader turned that into "count every row ever recorded" —
  so an agent with 900 requests behind it was over a "total 1000" cap the instant
  the cap was typed in, and at 1000 the gateway refused traffic the user had just
  asked to be allowed. A windowed ceiling is unchanged: there the window *is* the
  boundary, and cutting it at the ceiling's age would make the day's spend and
  the day's cap two different numbers.

  A provider cap with no reset period measures from the provider's own age, for
  the same reason at one remove: the cap is about what *this* provider has served.

### Changed

- **A conversation keeps its key, not just its provider.** A provider's key
  pool rotated per request — fine for spreading rate limits, but the upstream
  prompt cache is scoped to the account a key belongs to, so a pool whose keys
  are different accounts rebuilt the conversation's prefix on every turn, at
  full input price. Rotation is now **per new session**: a conversation stays
  on the pool entry it started on (the same stickiness the strategy layer
  gives a provider, one level down), and the spreading the pool exists for
  happens across sessions. A pin does not outlive its key — remove or disable
  the entry and the session is re-pinned, not failed. Requests that name no
  session rotate per request, as before. The pin is in-memory; a restart costs
  one cold prefix per live conversation, nothing more.

- **The placeholder key is the client key.** The table (`placeholder_keys` →
  `client_keys`), the store methods and the type are renamed after what the thing
  became; the value an agent carries is unchanged, so every existing takeover keeps
  working, with no limits and no allowlist — the reading that makes the migration
  behaviour-preserving. A metered row now records the key's **handle** (`ck-…`)
  rather than nothing, which is what a per-key ceiling counts; the handle survives
  a rotation and is not a credential, so no ledger or export quotes one.

### Added

- **One session list, two sources: `kiwano sessions`.** The gateway had two
  unrelated notions of "session" and neither could show a machine's sessions
  whole: the traffic it routed (one row per request, keyed by the session id an
  agent named) and the agents' own files (`kiwano history import`, which knows
  the project, the turns and the tools the gateway can never see). `kiwano
  sessions` merges them into one row per session id and says which side each row
  came from — `gateway`, `imported` or `both`.

  **The two sides are never added.** They describe overlapping-but-not-equal
  work (a retry is one turn in the file and two requests in the gateway), so
  where both have a field one side wins and the other's value is dropped: the
  **traffic** numbers win for requests, tokens and cost, the **file** numbers for
  the project, the span, the turns and the tools. Money stays per currency and is
  never converted, and rows that could not be priced are named
  (`2.50 USD (+3 unpriced)`) rather than folded into a total that is quietly
  short. It replaces `history sessions`, which showed the imported half alone —
  a session that ran entirely through the gateway was invisible there.
  `kiwano logs list` gained `--session` to open that session's requests, and
  `GET /api/sessions` is the endpoint both the CLI and a later app screen read.

## [0.3.0] - 2026-10-10

**The version that declares the split.** 0.2.13 made the app and the CLI clients
of the gateway — reads and writes over its admin API, the gateway the only writer
of the shared database, `kiwano reload` gone. That is a breaking change and it
shipped under a patch number; 0.3.0 is where the line is drawn, and it is also
where the other half of the cross-machine story landed.

### Added

- **The data plane can listen beyond loopback: `KIWANO_DATA_ADDR`.** Unset is
  `127.0.0.1`, which is every install today, so nothing changes unless you ask.
  Set it to a private address and the agents on *another* machine can reach a
  gateway on this one — which is what 0.2.13's release note described and could
  not deliver: a takeover issued from the second machine wrote the far machine's
  address, and the far machine was listening on its own loopback, so the address
  it wrote answered nothing.

- **`KIWANO_DATA_ALLOW_ANY`**, an address reachable from anywhere needs it. The
  private-range rule is the one the admin plane already applies (RFC1918,
  loopback, link-local, and the `100.64/10` a tailnet uses). The switch is
  **separate from the admin plane's** on purpose: that one is about credentials,
  this listener carries the requests and responses themselves, and an operator
  who has decided one may face the network has not thereby decided the other.

- **`/status` reports `data_host`** alongside `data_port`. A client used to
  compose an agent's URL from its own idea of where the daemon is, which stays
  wrong whenever the two planes are not on the same interface — and which is
  exactly how the bug above was possible.

### Fixed

- **A takeover from another machine now points the agent at an address that
  answers.** See `KIWANO_DATA_ADDR` above; this is the user-visible half of it,
  and the change is verifiable by taking one agent over and sending it a request.

- **The daemon's parseable ready line names the address it actually bound.** It
  said `127.0.0.1` because that was once the only possibility, and went on saying
  it after it was not. The line exists to be parsed by whoever started the
  process, so naming the wrong address is worse than not printing it.

### Changed

- **The cross-machine setup has a page:**
  [A gateway on another machine](docs/remote-gateway.md) — both planes, the five
  environment variables, where the admin token comes from, and the deployment
  requirement that comes with a plaintext transport: a private network or a VPN,
  never a public address. The `kiwano` CLI reference links to it, and so does the
  README.

## [0.2.13] - 2026-10-10

### Added

- **A daemon on another machine.** A client can now be pointed at a gateway that
  is not on the computer it runs on — `KIWANO_DAEMON_ADDR` for the address and
  `KIWANO_DAEMON_TOKEN` for its admin token — and everything the app and the CLI
  do travels over that connection. The admin plane gains a plaintext TCP form for
  it (see the deployment note below), and the data plane reports the port agents
  should be pointed at, so a takeover performed from the second machine writes
  *the far* machine's address rather than its own loopback.

- **The client keeps its own database.** A second file, `local.db`, appears
  beside `kiwano.db`, holding what is true of *this machine* and of nothing else:
  the directories you have declared for agents the detector cannot find, the
  marks that say which agents have had rules injected, and the backups a takeover
  can be undone from. On first launch those rows are adopted from the shared file
  — a one-time copy, idempotent, that leaves the originals where they are so a
  downgrade still finds them.

### Changed

- **Kiwano is Apache-2.0 from this version on.** It was GPL-3.0-or-later since
  0.1.6. The permissive licence drops the copyleft obligation for anyone reusing
  the code, and keeps an explicit patent grant — the two differences from MIT
  worth knowing. Versions up to and including 0.2.12 stay GPL-3.0-or-later:
  those are released, and a licence already granted cannot be taken back, so the
  split is by version rather than by file. `NOTICE` carries the copyright line;
  `THIRD-PARTY-NOTICES` is unchanged, because what Kiwano ports and depends on is
  MIT and ISC, both of which this licence can be combined with.

- **The app and the CLI are clients of the daemon now.** Both read and write
  through its admin API, and the daemon is the only process that opens the shared
  database for writing. Nothing on screen changes; what changes is who owns each
  row, which is what makes the cross-machine case above possible at all.

- **`kiwano status` with no gateway running says so and stops.** It used to read
  the local database and print how many providers, bindings and usage rows were
  configured. A client that answers from a database of its own is answering about
  a different machine the moment it is pointed at one, so the report is gone —
  exit code 1, unchanged, is still how a script tells the two states apart.

- **`kiwano providers edit` sends only the fields you name.** Editing a provider's
  name no longer re-sends its limits, its bindings or its advanced settings on
  the way past; the daemon applies what the command says and leaves the rest.

### Removed

- **`kiwano reload`, the global `--no-reload` flag, and the admin plane's
  `POST /reload`.** Every write route re-reads the route table itself — the
  process that writes a binding is the process that routes by it — so the command
  had nothing left to ask for. Scripts that called it can drop the call.

### Fixed

- **The provider screen no longer promises something the vendors forbid.** Adding
  a provider next to an agent that is signed in with an official subscription
  used to say official OAuth *"can't be proxied yet"* — a "yet" that reads as a
  backlog item. It is not one: Anthropic's terms (February 2026) restrict Free,
  Pro and Max credentials to Claude's own apps, and routing requests on a
  subscriber's behalf is named as the thing that is not allowed. The note now
  says that, and points at the path that is open — a provider with an API Key.

- **`kiwano providers edit` no longer clears the provider's default model.** The
  command has no flag for it, and the row it rebuilt always sent an empty one —
  so any edit, of any field, silently dropped it.

## [0.2.12] - 2026-10-07

### Added

- **The update notes arrive in your language.** A release body is written once,
  in English, and read in three places that all use the same string: the GitHub
  release page, the updater manifest, and the About row in Settings. Kiwano
  ships in four languages, so that row was the one place a reader met English
  because of how the text travels rather than because of what it said. The fix
  is in how the body is *written*: the English stays first and a translation
  goes below a marker naming its locale. A release with no translations reads
  exactly as every release before this one did, and a body that carries some
  translations but not the reader's gives them the English — not all four
  languages at once. The convention is in `CONTRIBUTING.md`, and this release
  is the first that could carry translations.

- **The CLI and the gateway build for Linux arm64.** `install.sh` used to stop on
  an ARM machine — *"there is no Linux arm64 build yet"* — which ruled out ARM
  servers (Graviton, Hetzner CAX, Oracle's free tier), a `linux/arm64` container
  on an Apple Silicon Mac, and every Raspberry Pi. The daemon is the whole point
  of installing on a machine like that, and it now installs the way it does
  anywhere else: one command, checksum-checked, no root. There is no arm64
  **desktop app** — that needs webkit2gtk and a desktop session, and nobody has
  asked to run a provider manager on an ARM desktop — so on that architecture
  `install.sh` is the entire experience. Issue #1 tracks the app, and anything
  else arm64 a user turns out to need.

### Changed

- **The docs switch language in place.** A reader on a translated page had one
  way to another language: back to the hub, then find the page again. The switch
  is now in the top bar — beside `Kiwano / kiwano.cc / GitHub / X`, where the
  site's own controls live rather than where the page list does — and every link
  is the same slug under another language's root, so switching keeps you on the
  page you were reading. Only the languages that page actually exists in are
  offered.

- **A release is built even when the environment cannot sign it, and says so.**
  A tag pushed where the signing credentials are incomplete used to fail before
  anything was built, which for a fork or a first tag means no release at all.
  It now produces a degraded build instead — an ad-hoc-signed macOS bundle, no
  updater artifacts, the download mirror left alone so installed copies are not
  offered it — with a warning banner on the release page naming what is missing.
  A secret that is present but malformed still fails the build, and shipping
  unsigned on purpose is now an explicit switch rather than a deleted step.

## [0.2.11] - 2026-10-05

### Added

- **The status bar says which version is running.** `get_footer_stats` has carried
  the app version since the command existed — the updater's own module opens by
  calling it "the version in the footer" — and nothing rendered it, so the one
  place a reader looks to answer "which version am I running?" was the one place
  that did not say. It sits at the far edge of the bar, in the same mono and
  muted grey as the totals beside it: a label standing after a control, not
  another control. The version itself comes from the same `tauri.conf.json` the
  updater compares against, so what the bar names is what the next check looks
  for.

  The live demo's status bar reads its version from `app/package.json` now,
  rather than a hand-written value — which, the moment this row became visible,
  was a claim a visitor could read: it said v0.1.2 while the page embedding the
  demo said v0.2.10.

## [0.2.10] - 2026-10-04

### Added

- **The update says which step it is on, and how fast.** Downloading an update
  used to show a percentage that had no time to move and then restart the app,
  which read as one long nothing: an installer is ~12 MB, so on a fast link the
  transfer is a second or two, and the work *after* it — verify the signature,
  unpack, replace the bundle, relaunch — emitted no progress at all, because
  nothing was watching that boundary. Three things changed. The updater now
  reports its phases, so the row says **Installing…** and **Restarting…** for
  the stretch that was silent. It reports bytes and speed — `6.2 / 12.3 MB ·
  5.8 MB/s` — because twenty chunk events over two seconds refill a small bar
  about twice, while a byte count moves on every one and still means something
  when the transfer is over before a percentage could. And the bar is drawn only
  when there is a length to draw it against: a bar pinned at 0% is what a
  stalled transfer looks like, so a server that sends no `Content-Length` gets
  the byte count and no bar rather than a frozen one. The banner carries the
  same numbers, since that is where the click happens.

### Changed

- **The landing page states things rather than citing them.** The release line
  leads with the release — the version sits in a pill of its own, saying
  "just released" in each language — and the footer reads `Built with ♥` where
  it used to carry a licence note about which project parts were ported from.
  That note was in the wrong place: the attribution that matters travels in the
  headers of the ported files and in `THIRD-PARTY-NOTICES`, both of which are
  unchanged. The page also ships without its comments now, which is 6 KB less
  over the wire — 16% of what a visitor downloads, because the comments are
  mostly Chinese and gzip barely helps with that.

## [0.2.9] - 2026-10-03

### Added

- **The app speaks Traditional Chinese and Japanese.** Four locales now, and the
  language row in Settings lists them by their own names: English, 简体中文,
  繁體中文, 日本語. The ids name the script rather than the region — `zh-Hans`
  and `zh-Hant`, because that is the difference between them, not the flag —
  so the system-language mapping sends `zh-TW`, `zh-HK` and `zh-MO` to
  Traditional and everything else Chinese to Simplified. Preferences written
  by an earlier build keep working: `zh-CN`, `zh` and `zh-SG` all read back as
  `zh-Hans`, because a preference is written once and read for the life of an
  install, and there is no migration for a value the user chose. One thing to
  say plainly: the Traditional and Japanese dictionaries are AI-produced and
  have not been reviewed by a native speaker. `docs/i18n.md` records that,
  along with the glossary they were written against, so a reader who finds a
  phrase wrong can fix it where it lives.

- **The documentation and the landing page, in the same four languages.** Every
  docs page now exists in all four — sixteen pages, each one alternating with
  the other three and an English `x-default`, with a hub per language and a
  sidebar that falls back to English for a page a language has not translated.
  On the landing page the language control became a menu of language names: a
  single button that flips to "the other" language stops meaning anything at
  three, and flags for languages are a category error at four (which flag is
  English, and is 繁體中文 Taiwan or Hong Kong?). The demo framed in the hero
  follows the choice, because it is the real application and speaks all four.

### Changed

- **The landing page fits a phone.** The nav collapses into a drawer below
  1080px — that is where it measured, the full bar needing 1041px in English,
  so every width between 641 and 1040 had been overflowing the header and
  pushing the download button off the screen. The hero's live demo is not
  loaded below 720px: a 900×600 desktop window in a 332px frame renders an
  unreadable application and costs 886 KB, so a phone keeps the still image and
  a link to open the demo in its own tab. The strategy diagrams keep their
  proportions inside a card that scrolls rather than clipping their text, and
  the grids stopped sizing themselves to their content.

- **The deploy no longer serves the site's own sources.** The Pages upload takes
  `site/` as it stands, and `site/src/` sat inside it — so `/src/index.html`
  was a publicly reachable page that was the *template*, with its CSS and JS
  placeholders unreplaced: an unstyled, scriptless copy of the home page's
  text. Three build steps compile those sources into what gets uploaded; the
  sources are now dropped between them and the upload.

### Fixed

- **Four of the hero's agent marks were invisible.** The row is brand marks on
  near-black, and the site's convention for a monochrome mark is a baked light
  fill — except for four that still said `fill="currentColor"`, which is right
  where the app renders them (it inlines the SVG, so the ink colour is
  inherited) and black through `<img>`, where there is nothing to inherit.
  Measured against the background, two of them were exactly the background's
  colour. They now carry the family's light fill, and Kimi uses the variant the
  app itself shows on a dark theme.

- **The first agent marks could not be scrolled to.** `justify-content: center`
  with `overflow-x: auto` splits the overflow across both ends, and a scroll
  container cannot scroll to a negative offset — at 390px the leftmost mark sat
  215px off-screen, which is Claude Code, Codex and Gemini: the three the row
  exists to name.

- **The hero no longer waits on a third-party script.** The still image was
  swapped for the demo on the iframe's `load` event, and a `defer` script that
  never resolves — Cloudflare's analytics beacon, from a network that cannot
  reach it — pins that event until the browser's own connection timeout. The
  demo had already mounted and painted inside the frame, invisibly, while the
  visitor looked at a picture. The swap now takes whichever comes first: the
  `load` event, the demo having painted something, or a backstop timer.

## [0.2.8] - 2026-09-30

### Added

- **An agent's note is written where it is read.** A user-defined agent takes
  an optional note when it is created — what the route is for — and until now
  that note could only be set in the dialog that creates it: it was shown on
  the agent's tab, and nothing could change it afterwards. It is now the second
  row of the agent's own dialog, on the same terms as its name: read as text,
  edited behind a pencil, saved explicitly. One difference, because it is
  optional: an emptied field saves as a cleared note rather than being refused.

- **The download section counts installer downloads, and says what that is.**
  A weekly job sums GitHub's installer download counts — with the release
  workflow's own fetches called out as a floor rather than quietly folded in,
  because a raw sum reads as a user count and it is not one. The line reads
  "downloads, not installs" over the number, and there is no estimate of
  installs anywhere: the one signal that would count them lives behind a
  credential this project does not hold.

### Changed

- **The window opens at 900×600** — the floor the screens were checked against,
  now the size it starts at. It still grows; it no longer shrinks, since the
  default is the minimum. Everything that quoted the old size follows it: the
  landing page's copy in both languages, the design notes, the demo's framing,
  and the screenshots and clip, which are new renders rather than the old ones
  at a different shape.

- **The landing page's strategy diagrams read as a gateway.** They were drawn
  as a bus with hand-tuned animation offsets, which after a re-layout told the
  wrong story: traffic left the hub late in the cycle and lit paths toward a
  provider that was not the one being served. Both legs are now generated from
  the measured geometry — one provider served at a time, from the cycle's first
  frame — and weighted round-robin, which spreads sessions rather than taking
  turns per request, shows three streams running at once with each provider's
  line connected to the hub.

- **An agent's tab names the agent and stops there.** The tab used to spend two
  rows on its own identity: the shared header, and a row under it carrying the
  agent's mark, its name, and the note (or the first config file a takeover
  rewrites, plus a count of the rest). The header now carries the agent's mark
  and name in the slot the All-agents tab uses for its counts, the icon onto
  everything else sits beside it, and the extra row is gone — those facts are
  read in the dialog that acts on them. A built-in that has not been taken over
  still shows nothing there.

### Fixed

- **Launch is dark from the first instant, not white.** Between the window
  appearing and React's first commit the webview had nothing to paint, so macOS
  showed a white rectangle for a second or three on every launch — reported on
  the installed build. The window's native background is now the theme colour,
  and the page carries a logo splash in plain HTML that the webview paints
  before the bundle has even loaded.

- **An agent's name keeps its place in the header.** Moving that name into the
  header put it in a contest it loses: the segment strip beside it is a scroll
  container, so it takes whatever it can, and with the dozen-odd segments a real
  install produces the name collapsed to zero width — an orphaned icon and no
  name at all. The name holds its size now, and the strip is the one that gives
  way, which is what it was built to do.

## [0.2.7] - 2026-09-29

### Added

- **Four more agents taken over: oh-my-pi, DeepSeek Harness, Command Code and
  HanaAgent** — twenty-two built-ins become twenty-six. Each one needed the
  gateway's rules applied to its own config format rather than a new mechanism,
  which is what the four have in common:
  - **oh-my-pi** keeps its selection in `config.yml` and its providers in
    `models.yml`; the entry declares `authHeader: true` because omp otherwise
    resolves the placeholder key and never sends it — and a request with no key
    is one the gateway refuses.
  - **DeepSeek Harness** boots from shipped rows and applies a per-profile patch
    list, so the endpoint is a row rather than a provider table: the `llm-deepseek`
    row gets the gateway's address and a credential name, the key itself goes in
    `~/.dsh/.env`, and the model the user selected is not touched. The list is
    edited as lines, because it is a live-reloaded layer full of comments and
    `!!js` expressions. Refused on a machine still on dsh < 0.1.5, and when dsh's
    own settings pin that row's endpoint — dsh resolves settings over the patch
    list, so the takeover would have routed nothing.
  - **Command Code** takes its `apiKey` only as a reference (a pasted raw secret
    is refused), so the key reaches it as a command reading a file Kiwano owns —
    the same mechanism Goose needs for its keyring.
  - **HanaAgent** keeps provider definitions in one global catalogue and each
    agent's selection in its own `config.yaml`; every agent is rewritten, and the
    catalogue declares the model ids they select. Refused until HanaAgent has run
    once, since the catalogue only exists from then.

- **A local server's brand mark now comes from its port.** The Apps row infers a
  provider's mark from its endpoint host, which cannot reach the local servers —
  every one of them is `localhost`. Ollama on its own default port (11434) was
  therefore a letter avatar while the same vendor on a hostname got its mark.
  Only ports a vendor ships as its own default are claimed; everything else keeps
  the letter avatar, which is the honest answer for an endpoint nothing knows.

- **The landing page's hero shot is the app itself, running.** The screenshot at
  the top of kiwano.cc is now the real application — the same screens, the same
  components — compiled for the browser over sample data, interactive, with the
  counters and quota rings moving. It loads only once a visitor scrolls to it,
  and pauses when it leaves the viewport; a visitor without JavaScript keeps the
  still image.

### Changed

- **The agent menu in the Apps screen reads in two columns** once the list
  outgrows one, and hangs from the "+" button's left edge — anchored at the end
  it grew leftwards, over the provider table it opens above.

## [0.2.6] - 2026-09-27

### Fixed

- **The template-endpoint add dialog no longer shreds itself.** The composed
  URL preview under the placeholder inputs carried no width constraint, so in
  the app's WebView the row's min-content was the full template URL — which
  propagated past the dialog's overflow clip and shoved everything left of
  the endpoint row (the entry chip, the name, the API key, the protocol
  badge) out past the window edge. Adding Bedrock, Azure Foundry or any of
  the other six template providers was unreadable; every other provider was
  unaffected because only their rows render a preview. The preview now
  shrinks to the space left over and truncates — the parameters live in the
  inputs above, and the URL tail that matters stays visible.

## [0.2.5] - 2026-09-27

### Added

- **Six more agents taken over: Aider, Continue, Crush, Droid, Goose and
  ZCode** — sixteen built-ins become twenty-two, each detected, rewritten to
  route through the gateway, and restored byte for byte when the takeover is
  switched off. The ones with a story: **Aider** is the first exclusive-switch
  agent since Grok Build — three global fields in `~/.aider.conf.yml`, not a
  provider list — and the model id rides an `openai/` prefix that forces
  LiteLLM's OpenAI-compatible route (LiteLLM strips it before forwarding, so
  the id arrives upstream verbatim). **Goose** resolves its config root
  through its own strategy (on macOS `~/Library/Application
  Support/Block/goose`, not the `~/.config/goose` its docs show) and has no
  literal-key field: the key rides an `auth: {command, args}` hook, because
  goose resolves custom-provider keys through its keyring and a key written
  to `secrets.yaml` is invisible to everyone whose keyring holds a goose
  blob. **ZCode** keeps one provider registry between its CLI and Desktop
  (`~/.zcode/v2/provider_config.json`), so one takeover affects both. **Continue**'s
  gateway entry is unshifted to the head of `models` scoped to
  `roles: [chat]` — its documented default is first-of-role, and the
  autocomplete and embed models stay the user's. **Crush** fills the
  `models.large` slot (`crush model large`'s own persistence) and must write
  all ten fields catwalk's model type requires, or Crush refuses the config.
  **Droid** refuses honestly when org policy sets `allowCustomModels: false` —
  writing a model the tool pretends does not exist would be a takeover in
  name only.

- **Template endpoints compose at add time.** The Hub (v67) publishes eight
  providers — Azure AI Foundry, Azure OpenAI, Bedrock, Cloudflare Workers AI,
  Databricks, OCI, SAP AI Core and watsonx — whose endpoint URL carries
  `{placeholder}` holes: a region, a resource name, an account id. The add
  dialog turns such a row into one input per placeholder, named by it, with
  the composed URL as a live preview underneath, and the probe, the model
  fetch and the save all unlock only when no hole is left. The saved provider
  holds the composed URL and nothing else — the gateway, metering and edit
  never see a template. With this, all eight become addable from the shelf
  for the first time.

### Fixed

- An agent the machine does not have never shows an **Enable Kiwano** tab:
  display follows detection, so a probe that has not answered (or failed)
  shows the custom agents only, and a taken-over agent whose binary has
  vanished reads the same way — no requests are flowing, so detection, not
  the takeover state, gates the tab.
- The declare menu knows MiMo Code's and MiniMax Code's logos.

### Docs

- The reference moved onto the site: **kiwano.cc/docs** serves getting
  started, agent takeover, strategies and the CLI reference in English and
  中文, rendered from `docs/*.md` by CI with reciprocal hreflang. The landing
  page gained a FAQ, and its strategy copy now says what the gateway does —
  roundrobin rotates per session, so a conversation keeps the prompt cache it
  already paid for.



### Added

- **A credential watch on the data plane.** The gateway has always scrubbed the
  credentials it knows out of the request log — its own provider keys by value,
  anything under a secret-shaped name, anything carrying a listed prefix. That
  is an allowlist and the module says so; a credential it had never seen, in a
  shape nobody listed, went to the provider untouched. It now reads the outgoing
  request for the shapes themselves and records what it found as a note on the
  request-log row: vendor key prefixes (OpenAI, Anthropic, GitHub, GitLab,
  Slack, AWS, Stripe, npm, PyPI, Docker, Google), JWTs, and PEM private-key
  headers. **It reports and never blocks.** By the time a finding exists the
  request has already been sent, so the honest description is "you find out it
  left" — nothing in this path can hold a request up or fail one. A finding
  carries the rule and a count and never the matched text: the body is stored
  anyway, and a note that repeated what it caught would be a second copy of the
  thing it warns about. `Settings → Local gateway → Credential watch` sets it to
  **Alert** (the default) or **Off**. Four limits, all deliberate and all
  written down where the code is: a credential in a format nobody listed passes;
  a payload encoded before sending passes; only traffic through the gateway is
  seen; and the finding is written into the request log, so with request logging
  off the watch has nowhere to report and stays quiet.

- **A finding is impossible to miss.** The request-log row wears a badge, the
  detail dialog shows the finding in its own block ("this request sent an API
  key or private key"), and a global banner under the nav names it and
  deep-links the row — dismissed or clicked, it acks, and a newer finding
  raises it again. Acknowledged findings survive a restart (the ack rides the
  shared settings KV).

- **Two new agents taken over: Xiaomi MiMo Code (`mimo`) and MiniMax Code
  (`mcode`)**, detected, rewritten to route through the gateway, and metered
  like the rest. MiMo's config is the doc's own JSONC shape; MiniMax's is read
  off its shipped CLI (the `mcode provider add` fields), whose custom-provider
  entry carries the API key in plaintext the same way a takeover does. Both
  keep the user's model id and swap only where the request goes; disabling
  restores the original file byte for byte.

- **A retry layer that respects the client's patience.** Same-provider retries
  now honour the upstream's `Retry-After` when it names a window (short ones
  are waited out; a longer one is handed on so failover can try another
  candidate), the backoff carries jitter so two agents do not retry in
  lockstep, and the whole retry plan — attempts plus waits — fits inside a
  budget under every known agent read timeout, because a retry that lands
  after the client hung up is money spent for nothing.

- **A breaker that knows why.** A 429 and a 500 are different problems: a rate
  limit now sets its own short pause (the upstream's window, or 5s) without
  counting toward the breaker, and two refused keys (401) open it with an
  **auth-failed** mark that surfaces as `kiwano_auth_failed` and as "invalid
  API key (401)" on the provider's row — the fix is a new key, not a wait.

- **A least-busy routing strategy.** Each request goes to the breaker-available
  candidate with the fewest requests in flight, priority order breaking ties;
  a running session keeps its provider, so the upstream prompt cache survives.

- **Gateway events, pushed.** The admin plane's `/events` stream now carries
  typed events — a credential finding, a billing-limit transition, a refused
  key — the moment they happen, and the app turns them into system
  notifications and tray-menu entries that deep-link where the event lives
  (the request-log detail, the provider's row). Usage ticks ride the same
  stream as before, coalesced as ever.

### Changed

- **The CSV export always carries the request and response bodies.** Bodies
  were recorded either way; the export was the one place they could be
  withheld — `logs export --include-bodies`, off unless asked, and a switch in
  the Logs export dialog. Both are gone. The argument is the one that removed
  the capture-side switch earlier: the log exists so a request can be looked at
  later, so a file that cannot show the body is that look failing, and both
  ends of the trip want the same payload. A row whose body was never stored
  still gets its two cells, empty, so every record in the file has the same
  column count and no reader has to branch. Two costs come with it, both
  deliberate: an export now reads `request_bodies`, which the metadata-only
  read used to skip, and a file that leaves the machine carries prompt text
  without being asked. **`logs export` no longer accepts `--include-bodies`** —
  a script passing it will fail on the unknown flag rather than silently
  exporting less.

- **A log row's note heading reads "Gateway notes" rather than "Sanitizer".**
  That field now carries a credential-watch finding as well as the compat shim's
  rewrites, and the old heading would have been a lie in front of the one place
  a user reads security information. The CSV column keeps its name, because
  renaming a column breaks whoever parses the file.

### Fixed

- A Hub catalog entry that names no primary protocol (its top-level `protocol`
  is empty — the endpoints each carry their own) no longer takes the Models
  shelf down with a render error; it renders without a protocol chip, and the
  detail dialog spells its endpoints out as ever.

## [0.2.3] - 2026-09-21

### Added

- **A compat shim on the passthrough path.** When an agent and a provider
  speak the same protocol, the gateway forwarded the request untouched —
  and a client that speaks a newer dialect than the upstream's parser got
  a bare 400 for its trouble. Claude Code's `thinking: adaptive` against
  a relay that only knows `enabled`/`disabled`; thinking blocks in
  assistant history replayed against a provider that did not produce them;
  Codex's `null` tool schemas against a strict JSON-Schema parser. Five
  separate failure reports, one missing layer. The shim now sanitizes each
  passthrough request by the provider's own protocol: unsupported thinking
  parameters are removed (never rewritten — a mapping would silently change
  generation behavior), thinking history is stripped whenever the client is
  not asking for thinking, and a `null` tool schema becomes the minimal
  object schema. Nothing else moves: a body with nothing to sanitize is
  forwarded byte-for-byte, so upstream prompt caches keep their prefix.
  And every change is recorded — the request log carries a notes line per
  action (the CSV export a column), so "what did the gateway do to my
  request" has an answer in the row itself. One switch in Settings turns
  the whole thing off; off means the client's exact bytes reach the
  upstream, 400s and all.

## [0.2.2] - 2026-09-21

### Added

- **A release smoke job.** When a release publishes, a workflow downloads
  each packaged artifact on its own platform, installs it (Windows
  silently; Linux runs the AppImage under Xvfb), launches the app, and
  proves the gateway came up — a probe to the data plane on every platform,
  the admin plane's `/status` matched against the released version on
  Linux, and the daemon's own `ready` log line. "Does the installed app
  actually run?" finally has an owner. A window screenshot rides along as
  evidence, never a gate.
- **A copy button beside the site's install command.** The one command a
  visitor is here to take away no longer needs a careful text selection.
  The icon is the state — copy, then a check for a beat — and the label
  follows the page language.

### Fixed

- **The Linux installer refuses what it cannot run.** The Linux bundles were
  built on Ubuntu 24.04, so an Ubuntu 20.04 server installed cleanly and then
  failed at first run with five bare `GLIBC_2.xx not found` lines — a real
  user hit exactly that. The Linux build now pins to 22.04, which widens
  support from 24.04-only to 22.04+ (glibc 2.35 is the floor; the desktop
  bundles build there too, since jammy ships webkit2gtk 4.1); the installer
  checks glibc — and names musl honestly — before it downloads anything; and
  README / INSTALL.md state the floor, with a from-source path for older
  systems, whose desktop app cannot work at all (20.04 has no webkit2gtk 4.1
  to link against).
- **An in-app update could be offered, downloaded, and then refused by its
  own signature.** v0.2.0 and v0.2.1's update manifest carried a wrong
  signature for the generic Windows entry — the updater reported "signature
  verification failed" however many times it retried, because it was handed
  the same bad pair every time. The manifests were rebuilt with each
  platform's own `.sig` asset (the bytes every installed copy actually
  verifies against), and both the GitHub release and the Cloudflare mirror
  now carry the corrected file.

  Two gates keep the whole class out, not just this instance:

  - **The mirror verifies before it publishes.** Every platform's signature
    is checked against the app's bundled updater key — minisign itself, the
    checker the updater behaves like — before anything reaches the mirror;
    a manifest a client would refuse is never allowed to be offered.
  - **The version-free mirror objects cache for at most a minute.** A
    version-free name is *reused* across releases, so the same URL can serve
    one version's bytes today and another's tomorrow. When the edge held the
    previous version's bytes longer than the gap between "new manifest
    published" and "new object fresh", a client was fed old bytes against a
    new signature. One minute bounds that window instead of the hours the
    edge was falling back to.

## [0.2.1] - 2026-09-20

### Fixed

- **No more cmd window at every launch (Windows).** `kiwanod.exe` is a console
  program, and a console child whose GUI parent has no console gets a fresh
  cmd window to carry its streams on Windows — which is what opened every time
  the app started. The daemon's stdout and stderr now go to NUL: no window is
  created, and the daemon still logs to its own files beside the database, so
  only the visible artifact of the streams disappears.

## [0.2.0] - 2026-09-20

### Added

- **The product speaks for the agents it serves.** The site's hero now reads
  *"By your agents, for your agents"*, and the feature story on the site and
  the README carries agent intelligence — `kiwano insights` scorecards and
  tuning advice, rule injection that writes picked findings back into each
  agent's own `CLAUDE.md` / `AGENTS.md`, and opt-in MCP self-query — beside
  the gateway's live numbers, conversation-draining strategies, and money
  ceilings written in the currency actually spent.

- **Custom headers that name an auth header say what they do.** A
  `Authorization` / `x-api-key` / `x-goog-api-key` custom header overrides
  the credential the gateway injects — the feature an Azure-style endpoint
  needs, and otherwise a silent way to send the wrong key upstream. The form
  warns the moment such a header is named.

- **Community plumbing.** A security policy, a contributor guide, issue
  templates, freshly captured UI screenshots, a demo poster, and the promo
  runbook that ships a cold-start launch.

### Fixed

- **Importing cc-switch reuses, and never overrides.** A provider already
  here for the same endpoint and protocol is reused rather than grown into a
  duplicate, and an agent that already has a route is left on it — re-running
  the migration is now safe against a Kiwano you have been using.

- **No home, no silent fallback.** `get_home_dir` used to fall back to the
  current directory, placing the shared database wherever the process
  happened to start; it now fails with an error that names the environment.
  And a gateway service running as a user other than the home's owner warns
  at startup, because the takeovers it writes land in files that user cannot
  read.

## [0.1.16] - 2026-09-20

### Added

- **A Features panel**, and the capabilities behind it. Seven switches on a new
  Settings card, all off by default: cost forecast, anomaly alerts, agent-budget
  alerts, MCP self-query, rule injection, tuning advice and the cache-shaping
  experiment. They are the applications mapped in
  `docs/request-logs-applications.md` that have landed, and each is gated by its
  own flag — the ones that write are reversible, and the way out of any of them
  works whether or not its flag is on.

- **Three more alerts.** The cost alert gains a **forecast** that warns before
  the month's spend slope passes a limit rather than after; an **anomaly** check
  that measures the last completed hour's error rate, mean latency and request
  volume against the trailing 7-day baseline (a storm shows up in the requests
  that never reached a provider); and **agent budgets**, so an agent that has
  spent its ceiling notifies instead of only being refused in silence. All three
  dedup through the same store the cost alert uses, so a restart does not
  re-notify.

- **`kiwano insights`** — how the agents spend their tokens, read back out of
  the request log. A per-agent scorecard (cache hit rate with writes in the
  denominator, median session context growth, reasoning share, retries), the
  definitions printed under the table, and four rules that turn the numbers into
  findings tagged `cache` / `bloat` / `retry` / `overhead` — each carrying the
  `request_logs` ids behind it, reopenable with `kiwano logs show`. Two honesty
  rules the first real run taught: an agent whose window is mostly errors earns
  no cache finding, and reasoning reads `–` rather than 0% when a provider never
  reports it. No amounts anywhere; cost stays the dashboard's job.

- **`kiwano mcp`** — a stdio MCP server so an agent can query its own stats:
  `get_usage_summary`, `get_insights` and `get_session_growth`, aggregates only.
  Request bodies never cross stdout.

- **`kiwano rules apply|remove|status`** — the insights findings that can be
  taught become instructions, appended to an agent's own `CLAUDE.md` /
  `AGENTS.md` inside a marker block. `remove` strips the block and restores the
  file from a backup byte for byte, the same machinery a takeover uses and under
  its own key, so injection is never part of the takeover state machine whose
  disable means "give the agent its whole config back".

- **Tuning advice**, two more findings in the same report: a provider whose
  error rate dwarfs the agent's other candidates, and a provider whose retries
  almost never rescue the request. Advice only — a finding never changes a
  route, and these carry no `rule`: they advise the user, not the agent.

- **`kiwano cache-experiment`** — the cache-shaping measurement from
  `docs/request-logs-applications.md` §3.1: the window's captured bodies grouped
  by session, and for each adjacent turn pair the shared-prefix ratio of the raw
  bodies against their canonicalized and whitelist-stripped forms. It closes
  with a verdict line so the read is a decision rather than a histogram.

- **The app's numbers move on their own.** A request that finished while someone
  was looking at Apps landed in the database and sat there until the next read.
  The gateway now ticks once per recorded request and streams those ticks to the
  app, which re-reads what is on screen — no polling. Cells whose numbers moved
  tint briefly (the tint holds while a burst is still moving, rather than
  strobing per request), and the tint is judged on the numbers themselves: one
  request re-reads every provider on screen, and a row that did not move stays
  quiet.

- **A dashboard "All" window, and deltas that are real.** The window picker
  gains **All** — everything the store holds — with the chart finding its own
  left edge and summing a week per bar once the span outgrows 62 days. The two
  percentages beside Requests and Avg Latency were hardcoded zeros, which
  rendered as a permanent "↑ 0%": an unimplemented figure wearing the clothes of
  a finished one. Both now compare the window with the one before it, of the
  same length, and the three cases are kept apart — a real 0%, and no comparable
  window at all (All, an empty earlier window, a latency nothing measured, which
  now draws nothing).

- **A money ceiling is written in the currency being spent.** The agent limit's
  unit picker offered the *display* currency, a preference about how numbers
  read, so an agent whose providers bill in CNY offered the one unit that is not
  its own. It now offers the currencies the agent's providers actually bill in.
  A new window starts in the agent's own currency when they agree on one, and
  the panel says what the gateway does when comparing: usage is converted into
  the ceiling's unit at the Hub's rates, the ceiling itself never converted.

- **Agent takeover moved to where the agent is.** Settings listed every built-in
  agent with its key and a switch — a list that grew with the registry, and
  whose rows mostly carried something that page could not do. What is left there
  is one summary line. The per-agent controls live in the agent's own settings
  in Apps, beside the config files they rewrite, and turning a takeover off is
  now a two-step control (the first click arms it) since it restores the agent's
  configuration.

- **A running conversation keeps its provider.** Quota and time-window used to
  move the whole agent the moment their condition flipped — mid-conversation,
  for whoever was talking — and that conversation paid for the switch by
  rebuilding a prompt cache its provider had already charged for once. Their
  condition now decides where a conversation *starts*; one already running
  finishes where it is. A candidate list pruned of providers over a limit still
  wins over a conversation in flight, and requests that name no session cannot
  be held (nothing distinguishes them from a new one).

- **A cache hit rate column** on the provider tables: the share of input-side
  tokens served from cache, over the same 7-day window as the usage cell. A
  window with no input-side tokens dashes rather than reading 0% — "nothing
  cached yet" is not "the cache never hit".

- **Two columns the request log was missing.** `reasoning_tokens` is a slice of
  `output_tokens`, never added to it: what it buys is the one number that
  separates "thought for a while" from "wrote a lot". `usage_missing` marks rows
  where the upstream reported no usage at all — written as zeros since the
  beginning, and indistinguishable from a request that genuinely used nothing.
  Both ride through the CSV export and the copied row.

- **An attempt that was retried, and a stream a client walked away from, both
  leave rows.** An attempt that failed after the upstream did work cost real
  money that appeared nowhere, and a client hanging up mid-stream produced no
  row at all. Each retry now writes its own row (the status the client never
  saw, and `usage_missing` when it cannot know), and an abandoned stream closes
  out with what the scanner read, marked `truncated`.

- **A chat client that never asked for usage gets metered anyway.** OpenAI chat
  completions only reports token counts when the request asked for them, so such
  a client's spend could not be seen. The gateway asks on its behalf and takes
  the extra chunk back out of the stream, line by line; the bytes a client that
  *did* ask for are untouched, byte for byte.

- **The log keeps everything until you say otherwise.** Retention and body-cap
  are now opt-in limits rather than defaults.

### Fixed

- **Session affinity read almost none of what the agents state.** Claude Code's
  `x-claude-code-session-id`, grok-build's, OpenCode's, and Codex's header and
  two body spellings were all ignored, so every conversation was a session of
  one — which is the cache loss the sticky table exists to prevent. An agent
  that states nothing at all now gets a fingerprint derived from its opening
  (system + first user turn), prefixed `derived:` so a guess is never mistaken
  for an id the client stated. Two takeovers needed work before their agents
  could send anything: OpenClaw and Hermes hand their base URL to an SDK that
  appends `/chat/completions`, so both now get the `/v1` suffix they were
  written without.

- **The sticky table remembered a position, not a provider**, so pruning one
  provider shifted every session pinned behind it onto a different one — the
  exact cache loss it exists to prevent. It holds provider ids now. And
  `roundrobin`'s table had no ceiling: one entry per session, kept for the life
  of the process, which stopped being free the moment Codex's own session id
  began to be read. It holds 4096, dropping the quietest quarter in one pass —
  least recently used, so eviction cannot take the slot out from under a live
  conversation.

- **The cache bucket has three spellings and only one was read**, so cache hits
  reported by two of the three flavours were counted as new input — which is
  what the cache hit rate column and every insights rule read.

- **The log's redaction covered one side of the exchange.** A credential echoed
  back in a response body was stored as it came.

- **UI**: the Cache column's header said "Cache" while its cell showed a rate
  (it reads "Cached" now); the strategy hint truncated exactly at the clause
  saying a running session keeps its provider, and wraps instead; and the window
  editor flagged a 22:00–06:00 window as invalid and silently dropped it, though
  the engine and the CLI both read start > end as crossing midnight.

## [0.1.15] - 2026-09-17

### Added

- **An agent can say which protocol it speaks.** A built-in agent carries the
  list of protocols its own clients use; a user-defined one is asked when it is
  created, and can change its answer in its dialog afterwards. The values are
  read off the wire format this app already writes into each tool's config —
  `wire_api = "responses"` for Codex, `api: "openai-completions"` for OpenClaw
  and WorkBuddy, `providers[].type = "openai"` for Kimi — so they are evidence
  rather than a catalogue of what each vendor also offers. It is a label:
  nothing routes, converts or refuses by it, the gateway still reads an
  inbound's protocol from the path it was called on, and an agent defined
  before the field existed reads "not specified" rather than a default nobody
  chose. `kiwano agents add --protocol` and a PROTOCOL column in `agents list`
  carry the same answer on the command line.

- **Cline CLI**, the fourteenth agent, over its own config file
  (`~/.cline/data/settings/providers.json`, moved by `CLINE_DIR`,
  `CLINE_DATA_DIR` or `CLINE_PROVIDER_SETTINGS_PATH`). It is the first agent
  that is neither additive nor an exclusive switch: Cline selects a provider
  slot by provider *id*, so there is no entry of ours to add and select. The
  takeover replaces the slot its own custom-endpoint option writes to, keeping
  that entry's model id and leaving the user's other slots alone, and imports
  the provider the agent was already using — named from its endpoint — so the
  first request after switching works without retyping anything.

  This is the Cline **CLI**. The VS Code extension keeps its state in VS Code's
  globalStorage and the OS keychain, which is not a file Kiwano can back up or
  restore, so that one is a user-defined agent — which is what that feature is
  for, and what `docs/custom-agents.md` now says.

### Fixed

- **A candidate row's two controls are 6px apart, not 40.** On the row that
  *is* the primary, the Pin renders invisible — it keeps its slot so the rows
  of one route stay aligned, which is deliberate — but it sat between the
  latency test and the remove button, so the row showed a button-wide hole
  between them.

## [0.1.14] - 2026-09-17

### Added

- **Four more agents: WorkBuddy, CodeBuddy Code, Kimi Code CLI and Qwen
  Code.** All four route through the gateway the same way the additive agents
  do — a `kiwano-gateway` entry written into the config the tool already has,
  with the user's own providers left in place and the original bytes restored
  on switch-off. Kimi takes over both generations (`~/.kimi/config.toml` and
  its successor's `~/.kimi-code/config.toml`, whose protocol name differs);
  Qwen's key goes in its own `env` block inside `settings.json`, so nothing
  touches the user's shell; WorkBuddy and CodeBuddy take over the first entry
  of their model list, keeping its id because that id is the model name the
  request goes upstream with.

  Not every agent can be routed this way, and the two that cannot are not
  listed rather than listed-and-broken: Antigravity CLI reads its endpoint
  from environment variables only (and its OAuth path is closed to third-party
  gateways), and Trae Agent keeps its config in the project directory it is
  launched from, which is not a place a per-agent takeover can reach.

- **Gemini CLI, over its own protocol.** Gemini CLI speaks Google's native
  Gemini API (`/v1beta/models/{model}:{action}`, `x-goog-api-key` auth), which
  the gateway now carries as a third protocol. It is passed through, not
  translated: the request reaches a Gemini provider in the shape it was sent,
  while Kiwano meters it, logs it and enforces the same limits as any other
  route. The agent is back in the registry with detection and one-click
  takeover — Gemini CLI reads its base URL and key from `~/.gemini/.env`, and
  that is the file takeover rewrites — and a provider can be added with
  `--protocol gemini` or from the dialog, Test button and model list included.

  What it does not do is convert. A Gemini inbound can only be forwarded to a
  provider that speaks Gemini, so this routes Gemini CLI at Google's own API; it
  does not make Gemini CLI reach DeepSeek or Kimi. cc-switch's `gemini` rows are
  still skipped on import — their settings are Gemini-CLI-shaped rather than a
  provider document — so a Gemini provider is added by hand.

  Schema v23 widens both protocol CHECK constraints to accept `gemini` again.
  It deletes nothing: the rows v15 removed stay removed.

- **Pointing Kiwano at an agent it cannot find.** A built-in agent's tab appears
  only when the detector finds its command, and there are installs it has no way
  to find: a packaged app inherits a narrower `PATH` than your shell, a tool can
  live outside every well-known prefix, and Windows ships `.cmd` shims. The `+`
  at the end of the agent strip opens a menu now — defining your own agent is
  still its first item — and under it are the built-ins the walk could not find.
  Picking one asks for the directory holding its command, which the detector
  then searches after the locations it is sure of and before `PATH`.

  The dialog shows the directories it looked in (the walk's own list, rather
  than a second copy that could drift), carries a **Check again** button for the
  case where you have just installed the tool, and checks a directory the moment
  you pick one — naming the file it found and the version that file printed.
  What it confirms is that the command runs; it cannot confirm that it is that
  agent's, since `--version` output has no shape shared across tools, and the
  dialog says so rather than implying a verification it cannot make.

- **An agent's config directory is read from your own shell.** A takeover writes
  into the file the agent actually reads, and several of these tools let an
  environment variable move it: Claude's `CLAUDE_CONFIG_DIR`, Codex's
  `CODEX_HOME`, OpenCode's `XDG_CONFIG_HOME`, plus the five the registry already
  named. Those five did nothing in the app — they were read from the app's own
  environment, which is launchd's and not the one your shell configures — so a
  relocated config was written to the default path instead, and the agent went
  on reading its own. Kiwano now asks your login shell what it exports, which is
  the only place that knows.

- **The agent strip reads in the order you would.** Agents already routed
  through the gateway, then the ones merely installed, then your own — and
  OpenCode wears its supplied mark rather than the registry's placeholder.
  A user-defined agent's name can be edited where its settings are, instead of
  deleting it and defining another (which lost its route, its key and its
  history).

### Fixed

- **The Windows home directory.** Kiwano read `HOME`, which Git/Cygwin/MSYS
  inject and which need not be the user profile — so on some Windows setups
  every agent config, and the database itself, were resolved from the wrong
  root. It asks the OS now, as the config readers always did, and the app, the
  CLI and the gateway share one resolver rather than three that had begun to
  differ.

- **A refusal says why.** Both places that enable a takeover discarded the
  backend's answer: the agent stayed exactly as it was and the user watched a
  spinner stop. Codex's own refusal — configure a custom provider before
  takeover — had been invisible for the same reason.

- **A takeover that replaces a config field says so.** Nine places in the
  rewriters replaced a field that was present but not the shape they needed. A
  user with `"provider": "anthropic"` in `opencode.json` — a plausible thing to
  have written — would find it replaced by an object holding the gateway entry,
  and nothing anywhere would have said so.

- **A variable that names no one place is refused rather than guessed at.** A
  relative `CODEX_HOME` is resolved by the tool against whatever directory it is
  run in, so it names not another location but one location per invocation, and
  writing the default instead was a takeover that read as done while the agent
  read something else. A probe that finds nothing also says so now, rather than
  leaving the click looking ignored.

- **The login-shell probe no longer needs the shell's syntax.** It asked the
  shell to run a `for` loop, and a loop is the one construct these shells do not
  write the same way — fish ends a block with `end`, not `done` — so for a fish
  user the probe failed silently and only the well-known directories were ever
  searched. It asks for the shell's environment instead, one word every shell
  runs the same way, and resolves the tools here.

- **The ported adapter messages are English.** They reached dialogs, request
  logs and the log file untranslated — the localized half of the dictionary is
  not where they live — so an English-speaking user read Chinese exactly where a
  failure was being explained. The adapter crate's warnings also reach the CLI's
  terminal now instead of being discarded.


## [0.1.13] - 2026-09-16

### Fixed

- **Timewindows follow the timezone you saved, not the host's (KIW-FUNC-001).**
  The Timewindow strategy picked its candidate with `chrono::Local`, and the
  Apps view mirrored the same mistake — so a gateway running on a UTC host for
  a UTC+8 user could hit its window at the wrong hour, and the UI would agree
  with the wrong answer. Both now read the persisted `tz_offset_minutes`, the
  same value quota and billing already used, and a cross-timezone test pins
  that a window resolves against the stored offset rather than the host zone.

- **Quota over-limit no longer pretends the first backup is serving
  (KIW-FUNC-002).** The route-planner keeps backups that are over the quota in
  a separate `fallback` list, the Apps view marks them with a `Fallback` badge
  (its tooltip says the runtime breaker decides, which is the honest contract),
  and the CLI's `*` marker follows the same `serving_agents` list.

- **Plan-quota refreshes run in parallel (KIW-OPS-001).** `refresh_plan_reports`
  awaited providers one by one, each up to its 15s timeout, so N unreachable
  providers delayed the new limit snapshot by N×15s while old limits kept
  serving. It now queries with `join_all` and publishes one evaluation, with
  tests that the queries do not serialize and that parked or query-less
  providers are skipped.

- **A refresh re-reads the screen in front of you, and reloads that can fail
  say so (KIW-UX-001/002/003).** The reload registry went from a single slot to
  a `Set`, so an embedded panel registering after its parent screen no longer
  overrides it — the Dashboard's Request Logs re-reads with the status-bar ⟳
  now. The Providers refresh errors go through the retryable error state
  instead of an unhandled rejection, stale rows stay visible under a banner,
  and the refresh scope is stated as "this screen": settings and agent
  detection are read at launch, not on every click.

### Security

- **`/metrics` redacts the identifiers and can require a token
  (KIW-PRIV-001).** The Prometheus endpoint stays open to tools that cannot
  hold the app's credentials, but its per-agent labels are now SHA-256-hashed
  unless the daemon runs with `KIWANO_METRICS_TOKEN` set — then it serves the
  full exposition only to `Authorization: Bearer <token>` and 401s everyone
  else. Constant-time compare, and the token itself never appears in logs.
  `/health` carries no identifiers and is unchanged.

- **The installer will not trust a mirror's self-checksum silently
  (KIW-SUP-001).** When github.com is unreachable, the mirror's own digest can
  prove a download is intact but not untampered, so installing against it is
  now opt-in (`--insecure-mirror-checksum`); without it the install refuses
  and names the two ways out.

- **Provider icons are pinned to local assets (KIW-SEC-001).** A registry
  contract test locks the icon table to build-time local imports and bare SVGs
  free of scripts and event handlers, and the README records that remote or
  Hub-served content must be sanitized and gated by a CSP before it renders.

## [0.1.12] - 2026-09-16

### Changed

- **The CLI prints tables.** Listings came out as columns of text separated by
  spaces, which is only readable while the columns happen to line up: a long
  provider id pushed everything after it, and there was no way to tell where one
  column ended and the next began. They are now MySQL-shaped — a `+---+` rule
  under the header and after the last row, `|` between the cells — and the
  columns of numbers (request counts, token counts, costs, latencies) hug their
  right edge, so they can be read by magnitude. The `usage` and `dashboard`
  splits come with them: they were hand-padded to the same shape, and are now
  the same renderer as everything else.

  A table is laid out to fit the terminal it is printed to. The widest columns
  give up space down to a floor of six characters and the cells that no longer
  fit are elided, so a narrow window gets a narrower table rather than a wrapped
  line. A pipe or a file has no width to fit, so nothing is narrowed and the
  table is written whole; `COLUMNS` overrides both, which is how a script asks
  for a specific layout. `--json` and stderr are untouched: this is the text
  branch of the same commands.

- **A refresh reads the data again instead of rebuilding the screen.** The status
  bar's ⟳ — and the Apps page's, which does the same work plus a forced quota
  query — used to remount whatever screen was open, so it reloaded that screen's
  data and threw away everything else with it: the Models shelf's category and
  search, the Dashboard's window and filters, where you had scrolled to. Each
  screen now publishes how to re-read itself and the button awaits that, so what
  came back changes and what you had chosen does not. It also shows that it is
  working, and that it finished: the glyph spins and the button disables until
  the last of the reads lands, then turns into a check for a moment and goes
  back. That acknowledgement is the point — the work is tens of milliseconds of
  local reads, so the spinner is a blink, and when nothing has changed the screen
  afterwards is identical to before. A refresh that found nothing new used to
  read exactly like a click that did nothing.

- **Hub sync and plan-quota queries are asynchronous.** Both went through
  `reqwest`'s *blocking* client, which is why each needed a thread of its own:
  the app's startup sync ran on a `std::thread`, and the gateway's quota patrol
  wrapped the refresh in `spawn_blocking` so a blocking client never had to be
  dropped inside the runtime. They now use the async client the rest of the
  daemon does, so both escapes are gone and the gateway no longer parks a worker
  thread on an HTTP call every time it checks a plan quota. Nothing to see from
  the outside: the same commands, with the same answers.

- **The latency test records what it measured.** An Apps row's Test button has
  always sent a real prompt and shown the number on the button, and that was the
  whole life of the measurement — which left the one case it could have settled
  with nowhere to go: a Status cell reading `No answer` while the endpoint plainly
  answers. The click now writes its verdict as that provider's health, beside the
  prober's and the provider's own traffic, and the row is re-read, so the cell
  shows what the click just found. It is also the only one of the three that works
  on demand — the traffic average needs traffic, and the prober only asks about
  providers that have none. The button is on an agent's rows as well as the All
  row's, since it measures the *provider* rather than the binding and both tabs
  read the one verdict; parking stays on the All tab, where it reads as what it
  is — an act on every agent at once.

  The three readings stay apart, and the cell says which it is showing: your own
  requests, the gateway's unsigned `GET`, or the test you ran. A verdict now
  carries the reason when there is one, and a refusal is the case that needed it:
  a 401 is the vendor answering and saying no to your key, which is not the same
  fact as nobody being home. It reads `Key refused`, with the vendor's own message
  in the tooltip, rather than joining `No answer` — reading it as silence sends
  the reader looking at the network instead of at the key.

## [0.1.11] - 2026-09-15

### Added

- **A provider's latency is back in the Status column, read from traffic rather
  than probed.** A background prober used to ask every endpoint every 30 seconds
  and the row showed `Healthy 287ms`; that went this morning, because it bought a
  request per provider per half-minute for a number that routed nothing. The
  number now comes from the requests the provider actually served — the average
  round trip over the last 24 hours, which the usage table already holds — and
  the probe only asks about providers with no traffic of their own in that
  window: one just added, or one idle since yesterday. The loop therefore costs a
  request a minute for the rows whose answer is not already on screen, and
  nothing for the rows in use.

  The two are not the same claim, and the cell says which it is showing: your own
  round trips went through the gateway with your key, while the probe is an
  unsigned `GET` to the endpoint — it proves something answers there, not that
  the key works — so each carries its own tooltip, and the probe's says when it
  ran. An endpoint that does not answer reads `No answer` rather than a latency;
  a parked provider still reads `Disabled`; and a provider with neither traffic
  nor a verdict yet says nothing at all, as before.

  The table the prober writes to comes back as migration v21 rather than by
  undoing v18: that migration's `DROP` has already run on every install, and the
  `CREATE` only ever lived in v1, which never runs again.

- **`kiwano import cc-switch` is documented.** The command reference now says what
  the import reads (`~/.cc-switch/cc-switch.db`, or the older `config.json`) and
  what it refuses to guess at — cc-switch's `gemini` rows, and a provider with no
  base URL or key — so the two questions a reader has before running it ("does it
  touch my cc-switch", "what happens to the rows it cannot map") are answered
  where they are asked. It stays out of the README's feature list on purpose:
  worth knowing before running the command, not before deciding what the project
  is.

### Changed

- **The landing page opens in English.** It carried Chinese inline and overrode it
  from an `en` dictionary, so a visitor whose browser asks for English got Chinese
  first and had to press a button to fix it. The default is now the other way
  round — the html is the English source and the dictionary carries Chinese — and
  the toggle still works in both directions; this flips which language is the
  fallback, it does not drop one. What describes the page rather than its content
  moved with it: the `lang` attribute, the title, the description, the og tags,
  and the two image `alt` texts, which were the only prose a screen reader got in
  a language the page no longer defaults to.

### Fixed

- **Four claims on the landing page did not survive being checked against the
  code**, and the page is what a visitor reads before downloading. Gemini CLI was
  named in the hero, the takeover card, step 02 and the meta description, and the
  gateway was said to normalize `anthropic / openai / gemini` — that protocol went
  with the `Protocol` enum before 0.1.8, so those now name Grok Build, the third
  agent takeover actually offers. The shelf was said to aggregate 177 providers
  where the Hub serves 19: the count is dropped rather than corrected, because the
  Hub owns that number and a new one only schedules the same drift. The macOS card
  said "Universal" while the release ships `aarch64` and `x64` separately, which
  the two buttons beneath it already said. And Windows now carries the SmartScreen
  warning the README has always given — an unsigned installer that stops on first
  launch reads as malware to anyone who was not told to expect it.

- **Saving a provider no longer strips the scheme from its endpoint.** The dialog
  is handed the endpoint as the app *shows* it — `https://` removed, the api path
  folded in — and hands that same value back on save, and nothing downstream put
  the scheme back: the gateway composes the upstream URL by concatenation and
  `reqwest` refuses a relative one. So opening a provider and saving it again
  quietly made it unroutable — every request to it failed at the transport layer
  while the row still read like a working provider, because the display strips
  the scheme either way. A stored endpoint is now an absolute URL, at every
  writer the dialog has (a new provider, an edited one, and the per-protocol
  endpoint rows) plus the takeover's import of an agent's own config, which is
  how a bare host arrives in the first place. `https://` unless the host is
  loopback, where the likely answer is a local server and the scheme is `http://`:
  guessing TLS at one fails at the handshake, before anything can say why.

## [0.1.10] - 2026-09-15

### Changed

- **The Models shelf prices in the provider's currency.** It converted every
  rate into the display currency from Settings, which turned a published figure
  into a derived one that moved with a preference and hid what the provider
  actually charges. Prices now show as published — `$0.27 / $1.10`, not
  `¥1.92 / ¥7.81` — and a group's price range is shown only when the rates it
  covers are in one currency. The display currency is the Dashboard's, where
  rolling mixed figures into a single number is the point.

- **The Models shelf's Category column is an icon.** A shield for official,
  layers for aggregate, boxes for third-party, a gift for the free tier — the
  glyphs the filter chips already carry, which is what makes an icon enough:
  the legend is the row directly above the table. The name stays as the
  tooltip and as the accessible name, and the width it gives back goes to the
  price.

- **The Models shelf says less per row.** The protocol column spelled every
  protocol out — `openai anthropic gemini` — in a table whose price cell is the
  one that truncates. Each protocol is now one letter (`O`, `A`, `G`) in its own
  colour, with the full name on hover and as the accessible name, and the width
  it gives back goes to the price.

- **Model prices now come only from the Hub.** They used to come from a table
  compiled into the binary as well, and the two had drifted apart: a machine
  that had never synced showed no providers on the shelf — that snapshot is
  already gone — yet still costed 192 models, 153 of them vendor rates the
  catalog had deliberately dropped. The compiled table is removed, so prices
  are seeded from the Hub's `models.json` and nothing else; until the first
  sync there are no rates and every cost reads "—". The seed also deletes rows
  the published document no longer carries, so a client that synced the larger
  table stops costing what was withdrawn — and if the Hub ever publishes an
  empty one, the app says so in its log rather than silently clearing it.

### Added

- **A provider can carry the prices you type for it.** The Hub prices the models
  of *its* catalog entries and a forwarded request is costed by looking that
  entry up, so a provider typed in by hand had no rate of its own: it was costed
  at whatever the general table happened to say about that model — or recorded
  unpriced, which left its spending limit with nothing to measure. The Custom
  add form now asks, on a pay-as-you-go provider, for the models it serves and
  their rates per million tokens (input, output, cache read, cache write).

  A declared rate outranks the Hub's, since it is the user's statement about
  what *this* provider charges, and it is consulted before the catalog entry the
  provider may also be linked to. A model left out still falls through to the
  Hub's table; a cache rate left blank is zero rather than the input rate —
  charging a cache read at the input price would invent a charge the vendor may
  not make, and would overstate the spend a limit is measured against. Prices
  are denominated in the currency the limit is in (one picker, because both are
  about what the provider bills), and a currency this machine cannot convert is
  refused rather than stored: the limit is compared against these numbers.

  The figures travel on the provider row, so a shared config carries them, and
  they are re-validated for the machine importing it the way a limit's currency
  already was. The CLI has no flag for them yet — `providers edit` leaves them
  alone rather than clearing them.

- **The Models shelf can be read by model.** The page lists providers; a
  toggle in its header now switches to the same catalog grouped by model, each
  model holding the providers that serve it — cheapest first — so "what does
  this cost elsewhere?" is a glance instead of 23 searches. A group appears when
  more than one provider serves the model (or when a search asked for it), a
  provider's price shows only when the entry prices *that* model, and the header
  states how many providers serve it and how many publish a price. It carries a
  price range only when the prices actually differ.

  Membership is the union of a provider's model lists and the model it prices:
  15 of the catalog's 71 priced entries price a model their own list spells
  differently (`openrouter` prices `gpt-5.2` while listing `openai/gpt-5.2`), so
  matching the lists alone would leave those prices in no group at all.

  Worth knowing before reading it as a comparison: today every provider charges
  the same for the same model, so most groups show one price repeated, and two
  thirds of the rows are providers that publish no price for that model. The
  view is what the per-provider pricing work was for — it starts showing real
  differences when the Hub starts publishing them.

- **The Models shelf says how you pay.** Every row has a Billing column —
  `Plan`, `Pay as you go` or `Unlimited` — and the header sorts it, ranked so
  that a click gathers the subscriptions at the top. Category does not answer
  that question on its own: the official entries split 14 pay-as-you-go to 16
  plan, and "which of these do I subscribe to?" is what that split is.

  For a plan provider the price cell now leads with the entry's one-liner —
  "from ¥49 /mo" — because that is what you would actually buy, while the
  per-token rates after it are what the same models cost metered. Fourteen of
  the nineteen plan entries were showing the rate and hiding the offer.

- **A price can belong to a provider.** The price table was keyed by model
  alone, so a model could carry exactly one price whoever served it, and a
  document that priced one model differently at two providers could not be
  loaded at all — which is why the Hub refused to publish one. Rows now name
  the catalog entry they belong to, and a forwarded request is costed at the
  provider it actually went through.

  A provider added from the shelf records which catalog entry it came from.
  That link has to be its own column: a local row is named `<slug>-<hex>`, so
  `Kimi (Moonshot)` is `kimi-moonshot-4f2a1c` while the catalog calls it
  `kimi`, and renaming a provider changes the name but not the id. A provider
  that no catalog entry prices falls back in a fixed order — the general price
  first, then the lowest-priced entry — instead of to whichever row was seeded
  last, which is what the old table did: a cost could move without any price
  moving.

  Providers that never went through the shelf — added by hand, from the command
  line, imported, or present before the column existed — are linked on their own
  where the answer is unambiguous: `providers add` infers the entry from the
  endpoint, and the app and `catalog sync` fill in the rest afterwards, once per
  provider. An endpoint naming no entry (self-hosted, an aggregator the Hub does
  not list) or two of them is left alone rather than guessed at, and a link that
  already exists is never re-derived. Note that linking an existing provider
  changes *future* costs only, and can therefore move a spend limit, without any
  price having changed.

## [0.1.9] - 2026-09-13

### Added

- **The command-line client can do everything the app can.** `kiwano-cli` had
  seven subcommands — providers, keys, usage, status, reload. `kiwano` covers
  the whole surface: agent takeover and restore, routing strategies (failover,
  roundrobin, timewindow, quota), candidate weights and time windows, request
  logs with filtering and CSV export, plan quota, the dashboard aggregates,
  settings, config export/import, catalog sync and cc-switch migration. See
  [docs/cli.md](docs/cli.md).

  The one that matters most on a server is `kiwano agents takeover`, which was
  not possible from a shell at all before: the gateway only routes keys it
  minted itself, so pointing an agent at the local port by hand produced a 401
  and nothing else.

- **A server bundle in every release.** `kiwano-<target>.tar.gz` contains the
  CLI, the gateway daemon, a systemd unit and install notes — no GUI, no
  display. Attested and checksummed like every other artifact.

- **`kiwano` gains a library.** The client is now `kiwano_cli` as well as a
  binary, so the command tree can be driven in-process by tests — 41
  integration tests exercise it against a temporary database, asserting on the
  exit code and on stdout and stderr separately.

- **The Models shelf shows what a provider actually costs.** The catalog has
  carried `desc` (one line of prose) and `price_ref` (the representative model's
  rates) for a while; this release starts reading them. The price column shows
  the model beside its input and output rates, converted into your display
  currency, and falls back to the description for the eleven providers that
  price no model at all. Sorting by price uses the input rate, and a provider
  with no published price stays last whichever way the arrow points — "no price"
  is a category of its own, not the cheapest one.

  The default order is providers you already have, then tag rank, then name.
  Alphabetical alone put whichever aggregators happened to be called `9527code`
  and `a6api` on the first screen, so a new user's whole impression of the
  catalog was decided by naming luck. Your sort choice is remembered.

  The detail dialog reads the description and drops the rows that held users /
  blurb / free offer — three of five prose fields the Hub was publishing empty
  in all 82 entries.

### Changed

- **The gateway daemon is now `kiwanod`.** It was `kiwano-gateway` — a name that
  read as a description rather than as a program, and one that made the server
  bundle look as though it shipped two things called Kiwano. The crate, its
  library and the binary all take the new name; the systemd unit is
  `kiwanod.service`.

  **Nothing else changes.** The admin socket, the data port, the database, the
  CLI's `kiwano gateway …` subcommands and the `KIWANO_GATEWAY_BIN` override are
  all untouched — `kiwanod` is the program, "gateway" is still what it does.

  **Installing over an existing server install is handled:** `install.sh` stops
  and removes the old unit and binary before starting the new one, and reports
  what it removed. Installing by hand needs that step done manually; see
  `INSTALL.md`.

  **One identifier deliberately keeps the old spelling.** The provider entry
  Kiwano writes into an agent's own config (for opencode, openclaw, hermes and
  pi) is still `kiwano-gateway`. That string is persisted in files under `$HOME`
  on every machine already taken over, and both the restore path and the
  takeover readers match on it exactly. Renaming it would have left those entries
  in place and unfindable — the agent still pointed at the gateway, with no way
  to restore it.

- **The privacy wording now describes what the code does.** The README, the app's
  own UI strings and the marketing site all said API keys are kept in the **OS
  keychain**. There is no keychain integration anywhere in this project — keys
  are stored in the clear in `~/.kiwano/kiwano.db`, protected by file
  permissions (directory `0700`, database `0600`, and the same on its `-wal` and
  `-shm`). A promise like that is read *before* someone downloads, so it should
  describe the shipped behaviour rather than the intended one; the wording now
  says keys are stored locally and readable only by your user.

  **Nothing about how keys are handled has changed — only the claim.** If you
  relied on the keychain statement, this is the correction to read. Keychain
  storage remains a sensible thing to build; it is not built.

- **The command-line client is now `kiwano`, and the desktop app's executable is
  `kiwano-app`.** The name was previously split the other way round — `kiwano`
  was the GUI and `kiwano-cli` the command-line client — which is backwards for
  a tool you run on a server. What you install from the desktop bundles is
  unchanged: the app is still called Kiwano, still ships as `Kiwano.app`,
  `Kiwano_x64.dmg` and friends, and updates in place. Only the executable inside
  changes name, and on Linux and Windows that means the installed command
  (`/usr/bin/kiwano-app`, `kiwano-app.exe`).

  > **Windows, one-time:** if you had *Launch at login* enabled, the login item
  > still names the app's executable as it was before this release —
  > `kiwano.exe`, which is now the name of the *command-line client*. Read that
  > carefully: the login item points at the old **desktop app**, sitting in the
  > install directory under a filename it no longer uses. The CLI is not
  > involved and never was (it was `kiwano-cli.exe` back then, and the app never
  > registered it). Left alone, you may get an old build of the app starting at
  > login.
  >
  > Reinstall once, or toggle *Launch at login* off and on, to re-register it
  > against `kiwano-app.exe`. macOS has no equivalent: its login item points at
  > the app bundle, which did not change.

- **`kiwano-cli` is gone**, with no compatibility alias. Everything it did is
  available under `kiwano`; the subcommands now nest (`keys …` under
  `providers keys …`), and its flags are otherwise unchanged.

- **`providers add --billing` uses the app's vocabulary.** `plan`, `payg` and
  `unl` are the canonical words; the old `subscription`, `metered` and
  `unlimited` are still accepted as aliases, so existing scripts keep working.
  What changes is the *plan* case: `--limit`, `--unit` and `--reset` are now
  **rejected** for a plan provider instead of being written to columns the app
  deliberately leaves empty. A plan's quota is tracked through the plan query,
  not a locally entered number. Passing those flags used to configure a limit
  that the app would never read.

- **`--json` output is now a single JSON document on stdout.** Diagnostics — the
  note about a route reload, warnings, errors — go to stderr. Previously a
  mutating command printed its reload note to stdout *after* the JSON, so
  `kiwano-cli --json providers add … | jq` failed to parse. Errors are still
  reported only on stderr, never as a JSON object on stdout, so a pipeline can
  tell "it failed" from "it printed something unexpected" by the exit code:
  0 success, 1 the answer is "no" (`status` with the gateway down), 2 usage
  error, 3 runtime error.

### Removed

- **The app no longer looks for a gateway on the pre-0.1.8 admin port.** 0.1.8
  moved the admin plane off loopback TCP onto a socket / named pipe, and kept a
  fallback that found and stopped a gateway from the older build on `:8310` (or
  whatever `KIWANO_ADMIN_PORT` named). No released version ever shipped a
  gateway on that transport — the population it reached was hand-built workspace
  binaries and stale `target/debug` copies — so the fallback is gone and the app
  speaks IPC alone. `KIWANO_ADMIN_PORT` is read nowhere now; `KIWANO_ADMIN_SOCKET`
  is the variable that moves the plane.

## [0.1.8] - 2026-09-12

### Security

- **The data plane no longer forwards a request it cannot attribute.** A
  request to :8317 whose API key was missing or unknown used to be attributed
  to an agent from the URL path and forwarded upstream on the operator's own
  credentials — so any program on the machine could spend through their
  providers. Such a request is now refused with 401 and is never forwarded; the
  only keys that route are the `kw-ag-…` placeholder keys Kiwano mints for
  agents it has taken over, and an agent that was not taken over talks to its
  real upstream directly and never touches the gateway.
- **The admin plane is no longer a port at all.** It was loopback TCP on :8310,
  where any local process could reach it. It is now a unix domain socket
  (`~/.kiwano/admin.sock` — 0700 directory, 0600 socket) or, on Windows, a
  per-user named pipe with an explicit ACL, so only a process running as you can
  reach it. `POST /reload` and `POST /shutdown` still require the token the
  gateway mints for itself on first run, but as a second layer rather than the
  only one: anything that can open the socket can also read the token out of the
  database, so it is the endpoint's permissions that keep other users out, and
  the token is what still applies if the two ever come apart. `GET /status`
  still answers without it — the app's liveness and version checks have to work
  against a gateway from an older build — but an unauthenticated caller gets
  only the gateway's identity, version and uptime, not the route table, provider
  ids or blocked reasons.
- **Credentials are stripped out of the request log.** The log keeps a row for
  every request the gateway routes, and several of its columns took whatever
  arrived. Query-string parameters were stored verbatim, so a `?key=…` — the
  shape several providers use — sat in the clear in a column the CSV export
  writes out. Headers were redacted only if their name was one of five, so a
  credential under any other name went through. And the upstream error text, the
  response header block, and the URL inside a transport-failure message each
  carried a copy of the query back in. All of them now go through one filter: a
  parameter or header whose name means "credential" has its value replaced, and
  the URL in an error message is the redacted one.
- **Credentials are stripped out of the body too.** Headers were already
  redacted, but the body was stored exactly as it arrived — so a key pasted into
  a prompt was written to the database in the clear and shown in the Logs detail
  panel. Bodies are now scrubbed: values under a secret-shaped key name, and
  anything matching a known credential shape (`sk-…`, the GitHub and Slack token
  prefixes, JWTs, and Kiwano's own `kw-ag-…` placeholders). Responses are
  scrubbed the same way — a provider that names the key it rejected puts it in
  the log by the same route a prompt would. It is a filter over what it
  recognises, not a detector: a credential in a shape it does not know is still
  stored as it was.
- **The database is owner-only on Windows too.** The Unix hardening (0700
  directory, 0600 file) has always been Unix-only, leaving the database that
  holds every provider key with inherited permissions on Windows. It now gets a
  protected ACL granting the current user alone.
- **Exporting a configuration no longer writes your API keys to the file.**
  The export is a dormant feature — no screen calls it yet — but it would have
  written every key in the clear the moment one did. Keys are left out unless
  explicitly asked for.

### Changed

- **The landing page opens in English.** It carried Chinese inline and overrode it
  from an `en` dictionary, so a visitor whose browser asks for English got Chinese
  first and had to press a button to fix it. The default is now the other way
  round — the html is the English source and the dictionary carries Chinese — and
  the toggle still works in both directions. What describes the page rather than
  its content moved with it: the `lang` attribute, the title, the description, the
  og tags, and the two image `alt` texts, which were the only prose a screen
  reader got in a language the page no longer defaults to.

### Fixed

- **A fresh install now has a working gateway.** Every build up to 0.1.7 bundled
  only the app, so on a machine that had never compiled Kiwano from source the
  gateway daemon was simply absent: the app opened, showed the gateway as down,
  and retried a spawn that could never succeed. The gateway is now built as part
  of the app build and placed beside the app binary — `Contents/MacOS/` in the
  macOS app, `usr/bin/` in the Linux packages, next to `kiwano.exe` on Windows —
  so a first install works on a machine that has never had Kiwano on it. Anyone
  already affected is fixed by updating: the update check runs in the app and
  never needed the gateway.
- **Taking over is reported from what is actually in the config file, not from
  a flag written beside it.** The switch was recorded before the agent's config
  was rewritten, so the Apps list could say an agent was taken over while its
  config was still untouched — and, after an interrupted takeover, the reverse.
  The state now comes from the config itself.
- **Restoring always reports the truth.** Turning a takeover off used to
  succeed silently when the saved original was gone, leaving the agent pointed
  at the local gateway with a placeholder key while the app said it had been
  restored. It now falls back — to the current provider, then to stripping the
  gateway route — and if it cannot restore you, it says so instead of claiming
  success.
- **A Codex configuration that Codex would refuse to start on is rejected
  before it is written,** rather than written and then blamed on Codex. Codex
  rejects a whole config over a missing provider name, a stale reserved provider
  id, or a key with no provider table to carry it; those are now caught (and,
  where it is lossless, repaired) before the switch, and the error says which
  one it was and what to change.

### Added

- **The interface speaks Simplified Chinese.** Settings → Language has offered
  only "English" since the beginning, disabled — it is a real choice now:
  *System*, *English* or *简体中文*. System follows the operating system, and is
  what a fresh install gets, so nothing changes for anyone whose machine is not
  in Chinese. The switch applies immediately and is remembered.
  What is translated is the app window: every screen, dialog, tooltip and
  screen-reader label. What is *not*, yet: text the app's background pieces
  produce — the tray menu, system notifications, error messages, the provider
  connection test, and the gateway's own status sentences. Those stay English
  for now. Product names (Claude Code, Codex, DeepSeek…) are names and do not
  change language with the interface.
- **The CSV export can include request and response bodies.** Bodies are always
  recorded — that is the point of the log — but a file you might share should not
  carry them unless you say so. The export asks; off, the file is the same 27
  metadata columns as before, and on, the two body columns are appended and the
  header row grows with them. (The setting that used to govern this was
  unreachable and only half-wired: turning it off silenced the request and left
  the response.)
- **A gateway left over from another version is replaced at startup.** The
  daemon deliberately outlives the app, so an upgrade can meet its predecessor
  still holding the port. A gateway whose version is not the app's own is now
  stopped over the private control channel — the graceful path, so the
  database's write-ahead log is checkpointed — and the bundled one takes its
  place. A gateway that matches is still adopted untouched.

### Changed

- **Settings no longer prints the Hub catalog URL.** It was a display-only row
  for a value nothing in the app can change, so it read as a setting you could
  edit and were not allowed to. The Hub card now says what the sync does and
  offers the button.

## [0.1.7] - 2026-09-11

### Added

- **A refresh button on Models**, beside the search box: it re-syncs the catalog
  from the Hub, so a provider published there since launch shows up without a
  restart. The icon spins while it checks and a failure reports itself in red;
  the sync is conditional on the Hub's side, so an unchanged catalog is still a
  completed check.

### Changed

- **The macOS build is signed with a Developer ID and notarized.** The app opens
  on a double-click: no more right-click → Open, and no more "unidentified
  developer" — from macOS 15 a notarized app is the only kind that opens without
  a detour through System Settings. This covers the disk image as well as the
  app inside it, which are assessed separately. Windows builds are still
  unsigned, so SmartScreen keeps warning there until a certificate is in place.

## [0.1.6] - 2026-09-11

### Added

- **Light mode**, alongside dark.
- **A log file**, written by the app and the gateway alike, rotated daily with
  seven days kept, and an *Open folder* button in Settings to reach it. Both
  processes previously wrote to stdout only, which a packaged app — started by
  launchd, with no terminal — sends to nothing.
- **CSV export for the Logs card**, with the date range chosen in the export
  dialog rather than committed to up front.
- **Billing limits enforced by the gateway**, so they hold whether or not the
  desktop app is running. A metered provider's spending cap and a plan's percent
  ceilings both take the provider out of the route table once reached and put it
  back when the period rolls over. A request whose every candidate is over its
  limit fails with 429 `provider_over_limit` rather than being served anyway.
- **The Apps card says when the gateway is refusing to route** to a provider,
  in the status column, and the Dashboard's By-provider card marks it too.
- **Costs in the provider's own currency**, including the spending limit
  denominated in it.
- **A trend chart worth reading**: columns, one metric at a time (requests or
  tokens), a bar per hour for *Today* and per day for *30 days*, and a readout
  that follows the hovered bar. The By-provider donut gains the same readout.
- Taking a takeover down from Settings, in the row where it is listed.

### Changed

- **Licence: Apache-2.0 → GPL-3.0-or-later.**
- Costs and limits are converted with the Hub's published rates, not a snapshot
  compiled into the binary.

### Removed

- **Two claims about privacy that were not true.** An *Anonymous usage reporting*
  switch, backed by no collection at all — the setting was declared and read by
  nothing, so it promised a pipeline that did not exist and implied the choice
  mattered. And "API keys never leave your device", when a key goes to the
  provider on every request, which is the point of the app. Settings now says
  what actually happens: nothing about your usage is sent, the only outbound
  requests are the Hub catalog and the update check, and a key reaches the
  provider it belongs to and no one else.

### Fixed

- The **agent filter never reached the backend** — the invoke argument was named
  `agentId` where the command takes `agent`, so every stat on the page ignored
  it while the provider filter worked.
- The **footer's "Today" started at UTC midnight**, which dropped the first
  eight hours of the day for anyone east of UTC.
- A stat and its chart now cover the **same days on the user's clock**, and so
  does the quota strategy's "today" — which used to reset at 08:00 for a UTC+8
  user.
- The **By-agent table ignored the agent filter**, so its rows could total more
  than the headline above them.
- A **pay-as-you-go spending limit never reached the Apps card**: it was stored,
  and dropped on read.
- The **currency selector could strand you on USD**, because the list came from
  what models are priced in rather than what conversion can target.
- Selects now show the selected **item's label**, not its raw id.
- **`single` fails on a limit** instead of silently promoting the backup. It is
  the one strategy that does not fail over, and it stayed that way.
- The **gateway stops by closing its store**, so SQLite checkpoints and the
  database is no longer left with a write-ahead log beside it.
- The **watchdog backs off** when respawns keep failing, rather than retrying
  every five seconds for as long as the app runs.
- The **login item is no longer re-registered on every launch**, which was
  making macOS announce "Background Items Added" each time.
- A takeover **removes the config files it created** rather than emptying them.
