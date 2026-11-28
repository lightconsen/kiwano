//! Full request logging (bodies + metadata) for the data plane.
//!
//! This is a local tool: every data-plane request is captured to
//! `request_logs` + `request_bodies` unless the user turns capture off
//! (`LogConfig`, reloaded from `gateway_settings` alongside the route
//! table). Logging on means bodies are recorded — there is no second switch
//! to turn them off, and the CSV export is the one place a body can be left
//! out of a file.
//!
//! Credentials are redacted by name before storage: header values under an
//! auth-shaped name ([`is_secret_header`]), [`SECRET_KEYS`]-named query
//! parameters ([`redact_query`]), and — in the bodies — [`SECRET_KEYS`]-named
//! JSON scalars plus recognizable token shapes ([`redact_body`]). Bodies are
//! then capped per body and stored lossy-UTF8 (they are JSON/SSE text in
//! practice).
//!
//! None of this is a detector, and none of it is a guarantee. The names are a
//! fixed allowlist and the shapes are literal prefixes, so a credential filed
//! under an unlisted name in an unrecognized shape is stored as it arrived.
//! Each function states its own limits — including [`is_secret_header`],
//! whose shape rule is deliberately broader than the rest.

use axum::http::{HeaderMap, StatusCode};

use crate::store::{now_rfc3339, RequestLogNew, Store};

/// Written in place of a redacted credential.
const REDACTED: &str = "[REDACTED]";

/// Names whose *scalar* value is a credential, in normalized form (see
/// `normalize_key`): lowercased with `_`/`-` removed, so `api_key`, `apiKey`
/// and `API-KEY` are one entry.
///
/// This is an allowlist of names, not a substring match: `max_tokens` and
/// `token_count` do not normalize to `token` and are left alone. The cost is
/// the mirror image — a credential filed under a name not listed here
/// (`session_token`, `bearer_key`, …) is only caught if its *value* matches a
/// known shape below.
///
/// The same list drives both halves of the metadata capture (a JSON key name
/// in a body, a parameter name in a query string), so it has to cover the
/// query-string spellings too — a vendor that takes its credential as
/// `?key=AIza…` never puts it in the body, where the scrubber would see it.
const SECRET_KEYS: &[&str] = &[
    "key",
    "apikey",
    "xapikey",
    "xgoogapikey",
    "authorization",
    "proxyauthorization",
    "token",
    "accesstoken",
    "refreshtoken",
    "secret",
    "clientsecret",
    "privatekey",
    "password",
    "passwd",
    "cookie",
    "setcookie",
];

/// Credential *shapes* recognized inside free text (a JSON string value, an
/// SSE `data:` payload that is not itself JSON, a plain-text body).
///
/// A pasted key has no JSON key name to match on — it sits inside
/// `messages[].content` as ordinary text — so shape detection is the only
/// thing that catches the reported case. The list is deliberately short and
/// anchored on prefixes that are near-unique to credentials, with a minimum
/// tail length so a passing mention (`Bearer token`, `sk-` in prose) is not
/// rewritten. `(prefix, min_tail)`.
const TOKEN_PREFIXES: &[(&str, usize)] = &[
    ("sk-", 20),   // OpenAI / Anthropic / OpenRouter style
    ("kw-ag-", 8), // kiwano's own agent placeholder keys
    ("ghp_", 20),  // GitHub PATs
    ("gho_", 20),
    ("ghu_", 20),
    ("ghs_", 20),
    ("ghr_", 20),
    ("github_pat_", 20),
    ("xoxb-", 20), // Slack
    ("xoxp-", 20),
    ("xoxa-", 20),
    ("xoxr-", 20),
    ("xoxs-", 20),
    ("AKIA", 16), // AWS access key id
    ("Bearer ", 20),
];

/// Normalize a JSON key for comparison: lowercase, `_`/`-` stripped.
fn normalize_key(key: &str) -> String {
    key.chars()
        .filter(|c| *c != '_' && *c != '-')
        .flat_map(char::to_lowercase)
        .collect()
}

/// True when a key name means "the value is a credential".
fn is_secret_key(key: &str) -> bool {
    SECRET_KEYS.contains(&normalize_key(key).as_str())
}

/// True when a header name means "the value is a credential".
///
/// A *rule*, not a list, over the same `normalize_key` normalization the body
/// scrubber uses: redacted when the normalized name is exactly
/// `authorization`/`proxyauthorization`, is `cookie`/`setcookie`, or merely
/// *contains* `apikey`, `auth`, `token` or `secret`. A rule is what a fixed
/// five-name list could not be: `x-goog-api-key`, `x-auth-token`,
/// `x-amz-security-token` and whatever the next provider invents all land on
/// one of those shapes without an edit here.
///
/// Deliberately over-broad, and the false positives are worth naming:
/// `authentication-info` and `www-authenticate` (challenge headers, not
/// credentials), `authority` (HTTP/2's host pseudo-header) and any header
/// that merely mentions a token are redacted too. The cost is a missing value
/// in a local audit trail; the alternative is a live key in one. Ordinary
/// traffic is untouched — `content-type`, `user-agent`, `x-request-id`,
/// `x-api-version` and `accept-encoding` normalize to none of these shapes.
fn is_secret_header(name: &str) -> bool {
    let n = normalize_key(name);
    n == "authorization"
        || n == "proxyauthorization"
        || n == "cookie"
        || n == "setcookie"
        || n.contains("apikey")
        || n.contains("auth")
        || n.contains("token")
        || n.contains("secret")
}

/// Redact the credential values of a raw query string, keeping the parameter
/// names so the log still reads: `?key=AIza…&model=x` becomes
/// `?key=[REDACTED]&model=x`.
///
/// Matching is by name, through the same [`normalize_key`] / [`SECRET_KEYS`]
/// pair the body scrubber uses, so `key`, `api_key` and `API-KEY` all hit.
/// Repeated parameters are each redacted (the loop never stops at the first),
/// and a bare parameter with no `=` has no value to leak and is copied
/// through. The whole string is preserved otherwise — this rewrites values,
/// never drops a parameter.
fn redact_query(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    for (i, pair) in query.split('&').enumerate() {
        if i > 0 {
            out.push('&');
        }
        match pair.split_once('=') {
            Some((name, _)) if is_secret_key(name) => {
                out.push_str(name);
                out.push('=');
                out.push_str(REDACTED);
            }
            _ => out.push_str(pair),
        }
    }
    out
}

/// Redact the credential parameters of a URL, leaving everything before the
/// `?` — scheme, host, path — untouched.
///
/// Used on the URL as it appears in a *message* being logged. The URL the
/// request is actually sent to is never passed through here.
pub(crate) fn redact_url(url: &str) -> String {
    match url.split_once('?') {
        Some((head, query)) => format!("{head}?{}", redact_query(query)),
        None => url.to_string(),
    }
}

/// Redact credentials from a parsed JSON value in place.
///
/// Returns `true` when anything changed (so a clean body can be stored
/// verbatim, byte for byte).
///
/// A secret key with a *container* value (`"auth": {"type": "x"}`) recurses
/// instead of being blanked: the container is structure, the credential is a
/// scalar somewhere inside it.
fn scrub_json(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => {
            let mut changed = false;
            for (key, val) in map.iter_mut() {
                if is_secret_key(key) && !val.is_object() && !val.is_array() && !val.is_null() {
                    *val = serde_json::Value::String(REDACTED.to_string());
                    changed = true;
                } else {
                    changed |= scrub_json(val);
                }
            }
            changed
        }
        serde_json::Value::Array(items) => {
            let mut changed = false;
            for item in items.iter_mut() {
                changed |= scrub_json(item);
            }
            changed
        }
        serde_json::Value::String(s) => {
            let scrubbed = scrub_shapes(s);
            let changed = scrubbed != *s;
            if changed {
                *s = scrubbed;
            }
            changed
        }
        _ => false,
    }
}

/// Bytes that may appear inside a credential token. Deliberately excludes `.`,
/// which is only significant for JWTs (see `jwt_len`).
pub(crate) fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Length of the run of token bytes at the start of `bytes`.
pub(crate) fn token_run_len(bytes: &[u8]) -> usize {
    bytes.iter().take_while(|b| is_token_byte(**b)).count()
}

/// Length of a JWT at the start of `text`, when there is one.
///
/// `eyJ` is the base64 of `{"`, so a `eyJ…` run carrying two `.` separators
/// and enough material is a JWT with very high confidence — no delimiter
/// needed to avoid false positives on prose.
pub(crate) fn jwt_len(text: &str) -> Option<usize> {
    const HEAD: &str = "eyJ";
    if !text.starts_with(HEAD) {
        return None;
    }
    let bytes = text.as_bytes();
    let (mut i, mut dots, mut end) = (HEAD.len(), 0usize, HEAD.len());
    while i < bytes.len() {
        match bytes[i] {
            b if is_token_byte(b) => end = i + 1,
            b'.' => dots += 1,
            _ => break,
        }
        i += 1;
    }
    (dots >= 2 && end - HEAD.len() >= 30).then_some(end)
}

/// Replace known credential shapes in `text` with [`REDACTED`].
///
/// No regex, and nothing like one: the matches are literal prefixes plus a
/// token-character run, so the only text ever rewritten is a run that looks
/// like a credential.
fn scrub_shapes(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for (i, _) in text.char_indices() {
        // A match must start a token: `task-sk-…` is a word, not a key.
        if i > 0 && is_token_byte(bytes[i - 1]) {
            continue;
        }
        let rest = &text[i..];
        let mut len = None;
        for &(prefix, min_tail) in TOKEN_PREFIXES {
            if let Some(after) = rest.strip_prefix(prefix) {
                let run = token_run_len(after.as_bytes());
                if run >= min_tail {
                    len = Some(prefix.len() + run);
                }
                break;
            }
        }
        if let Some(len) = len.or_else(|| jwt_len(rest)) {
            spans.push((i, i + len));
        }
    }
    if spans.is_empty() {
        return text.to_string();
    }
    // **Merge overlapping matches before rewriting.** A JWT's payload segment
    // starts with `eyJ` as well (it is base64 of `{"`), and the scan only
    // skips positions inside a token run — a `.` is not a token byte, so the
    // payload began a second match *inside* the first. Rewriting those in
    // order sliced `text[cursor..start]` with `start` behind `cursor` and
    // panicked the daemon; and even without the panic the second rewrite
    // would have left the first match's tail in the log. The union of the two
    // is one credential, so one `[REDACTED]` is the right answer.
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        match merged.last_mut() {
            Some((_, last_end)) if start < *last_end => *last_end = (*last_end).max(end),
            _ => merged.push((start, end)),
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end) in merged {
        out.push_str(&text[cursor..start]);
        out.push_str(REDACTED);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Redact one line of a non-JSON body: an SSE `data:` line gets its payload
/// parsed and scrubbed structurally, anything else only shape-scanned.
fn scrub_line(line: &str) -> String {
    if let Some(payload) = line.strip_prefix("data:") {
        let (gap, body) = match payload.strip_prefix(' ') {
            Some(rest) => (" ", rest),
            None => ("", payload),
        };
        if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(body) {
            if scrub_json(&mut value) {
                if let Ok(json) = serde_json::to_string(&value) {
                    return format!("data:{gap}{json}");
                }
            }
        }
    }
    scrub_shapes(line)
}

/// Redact credentials from a captured body before it is stored.
///
/// What this does:
/// - A body that parses as one JSON document is walked structurally: scalar
///   values under a [`SECRET_KEYS`] name are replaced, and every string value
///   is scanned for a [`TOKEN_PREFIXES`] / JWT shape. That second half is what
///   catches a key pasted *into a prompt*, which no key name would flag.
/// - Anything else (SSE, NDJSON, plain text) is handled line by line: a
///   `data: {…}` payload is parsed and scrubbed structurally when it parses,
///   and every line is shape-scanned.
///
/// What this does not do, stated honestly:
/// - It is an allowlist of names and shapes, not a detector. A credential in
///   an unrecognized shape, under an unrecognized key name, is stored as-is.
///   No amount of regex fixes that — it would only trade misses for false
///   positives, rewriting a request body that is supposed to be a faithful
///   record. That trade is not worth taking, so there is no free-text regex.
/// - The body is capped before redaction (the cap bounds this work), so a
///   credential that straddles the cut or lives only in the discarded tail is
///   not scanned. The stored body is already lossy there.
/// - A body that parses as JSON is re-serialized only when something was
///   actually redacted, so a clean body keeps its exact bytes. A rewritten
///   one is compacted (key order survives: `serde_json` is built with
///   `preserve_order` via `kiwano-adapters`).
///
/// The credentials this install knows about, so a body can be scrubbed by
/// *value* and not only by name or shape.
///
/// The name allowlist and the token shapes are guesses about what a credential
/// looks like. This is not a guess: these are the exact strings the user's
/// providers are configured with, and they cover the case neither of the other
/// two can — a real key the agent read out of a config file and pasted into a
/// prompt, under no recognizable name.
///
/// Built from the store (`providers.api_key` and the rotating `api_keys`) and
/// refreshed with the rest of the gateway's cached configuration, so a key
/// added in the UI is scrubbed by the next request rather than the next
/// restart.
#[derive(Debug, Default, Clone)]
pub struct Redactor {
    secrets: Vec<String>,
}

/// Shortest value worth matching. A key shorter than this would be a string
/// that occurs in ordinary prose — and redacting those would gut the log to
/// protect nothing. Every real provider credential is far longer.
const MIN_SECRET_LEN: usize = 12;

impl Redactor {
    /// From raw credential values, keeping the ones long enough to be
    /// credentials and ordering them so a shorter key inside a longer one
    /// cannot leave the longer one's tail visible.
    pub fn from_values<I: IntoIterator<Item = String>>(values: I) -> Self {
        let mut secrets: Vec<String> = values
            .into_iter()
            .filter(|s| s.len() >= MIN_SECRET_LEN)
            .collect();
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        secrets.dedup();
        Redactor { secrets }
    }

    /// The credentials a store currently holds. Errors are not the caller's
    /// problem: a redactor that cannot be built scrubs by name and shape alone,
    /// which is what every request got before this existed.
    pub fn from_store(store: &Store) -> Self {
        let mut secrets: Vec<String> = Vec::new();
        let providers = store.list_providers().unwrap_or_default();
        for p in &providers {
            if let Some(k) = p.api_key.as_deref() {
                secrets.push(k.to_string());
            }
            // The rotating pool is credentials too: a request may have gone
            // upstream with any of them.
            for k in store.list_api_keys(&p.id).unwrap_or_default() {
                secrets.push(k.api_key);
            }
        }
        // And the client keys, which are the credentials this gateway *hands
        // out*: an agent's config carries one, so a captured body, a header dump
        // or an echoed error can carry one too. They are stored in the clear for
        // the reasons `store::ClientKey` gives, and this is the other half of
        // that bargain — the copy that would otherwise survive in a log.
        for k in store.list_client_keys().unwrap_or_default() {
            secrets.push(k.key);
        }
        Redactor::from_values(secrets)
    }

    /// Replace every occurrence of a known credential. Literal matching, not a
    /// pattern: the point is that these exact strings cannot survive, and a
    /// heuristic that nearly matches would be the thing this exists to stop
    /// relying on.
    fn scrub(&self, text: &str) -> String {
        let mut out = text.to_string();
        for secret in &self.secrets {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), REDACTED);
            }
        }
        out
    }

    /// How many credentials it holds — for tests and for a caller that wants to
    /// report whether value matching is in play at all.
    pub fn len(&self) -> usize {
        self.secrets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.secrets.is_empty()
    }
}

fn redact_body(text: &str, secrets: &Redactor) -> String {
    // By value first: it is the only pass that is a guarantee rather than a
    // rule, and running it last would mean re-serializing a body it had just
    // changed. What it catches is a credential sitting in free text, where the
    // name pass has nothing to match on and the shape pass only recognizes
    // prefixes someone thought to list.
    let text = &secrets.scrub(text);
    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(text) {
        if scrub_json(&mut value) {
            if let Ok(json) = serde_json::to_string(&value) {
                return json;
            }
        }
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&scrub_line(line));
    }
    out
}

/// Serialize headers as JSON with credential values replaced by [`REDACTED`].
///
/// The name is kept and only the value is lost: that a client sent an
/// `x-api-key` is not a secret, and dropping the pair entirely would hide the
/// fact that one was sent. Repeated names collapse to their last value, the
/// way `serde_json::Map` always has.
///
/// Both directions go through this one function — the response side has its
/// own share of credentials (`set-cookie` above all), and a second serializer
/// is exactly where a redaction rule goes to be forgotten.
pub(crate) fn redact_headers(headers: &HeaderMap) -> String {
    let mut map = serde_json::Map::new();
    for (name, value) in headers.iter() {
        let v = if is_secret_header(name.as_str()) {
            REDACTED.to_string()
        } else {
            value
                .to_str()
                .map(str::to_string)
                .unwrap_or_else(|_| "<binary>".to_string())
        };
        map.insert(name.as_str().to_string(), serde_json::Value::String(v));
    }
    serde_json::to_string(&map).unwrap_or_else(|_| "{}".to_string())
}

/// Request-side capture, created once per request in `handle()` and carried
/// through the forward leg; `None` while logging is disabled.
#[derive(Debug, Clone)]
pub struct RequestCapture {
    pub ts: String,
    pub method: String,
    pub path: String,
    /// Query string as sent, with credential values redacted by
    /// [`redact_query`] — the raw query never reaches this struct.
    pub query: Option<String>,
    pub session_id: Option<String>,
    pub request_headers: Option<String>,
    /// Credential-redacted lossy-UTF8 body, truncated to `max_body_bytes`.
    pub request_body: Option<String>,
    pub request_size: i64,
    pub truncated: bool,
    /// What the outbound credential detector found in this request, already
    /// rendered as note lines — `None` when it found nothing or was not run.
    ///
    /// It lives here because this is the struct that travels from the request
    /// entry point to the forward leg, and the note is composed there with the
    /// compat shim's ([`crate::forward`]). Set from `data.rs`, next to the
    /// capture, because that is where the body and the setting are both in
    /// scope.
    pub dlp_note: Option<String>,
    /// Assistant turns in this request's conversation, from
    /// [`count_turns`]. `None` when the request named no conversation.
    pub turns: Option<i64>,
}

impl RequestCapture {
    /// Start a capture for an inbound request; `None` when disabled.
    pub fn start(
        enabled: bool,
        method: &str,
        path: &str,
        query: Option<&str>,
        headers: &HeaderMap,
    ) -> Option<Self> {
        if !enabled {
            return None;
        }
        Some(RequestCapture {
            ts: now_rfc3339(),
            method: method.to_string(),
            path: path.to_string(),
            query: query.map(redact_query),
            session_id: None,
            request_headers: Some(redact_headers(headers)),
            request_body: None,
            request_size: 0,
            truncated: false,
            dlp_note: None,
            turns: None,
        })
    }

    /// Attach the (possibly truncated) request body. The original byte size is
    /// recorded whether or not the text is stored, and `truncated` reports the
    /// cap. Credentials are redacted by [`redact_body`] before the text is
    /// stored.
    pub fn set_body(&mut self, body: &[u8], max_body_bytes: Option<usize>, secrets: &Redactor) {
        self.request_size = body.len() as i64;
        // Counted from the bytes the client sent, before the capture cap cuts
        // them: the turn count is one number, and a truncated tail would only
        // ever lower it.
        self.turns = count_turns(body);
        // The same cap-then-redact the response side uses, rather than a
        // second copy of it: the two halves of one exchange should cut and
        // scrub at the same place, and a rule stated twice is a rule that can
        // come apart.
        let (text, truncated) = cap_body(body, max_body_bytes, secrets);
        self.truncated = truncated;
        self.request_body = Some(text);
    }

    /// Record a size for a request whose body was never read.
    ///
    /// The one caller is the 413 path: the request was refused at the read, so
    /// there are no bytes to measure and no turn count to take. What the client
    /// declared in `Content-Length` is still the size it meant to send, and a
    /// row that says so is a row a reader can act on — a zero reads as "empty
    /// request", which is the opposite of the problem.
    pub fn set_declared_size(&mut self, declared: i64) {
        self.request_size = declared;
    }
}

/// How many assistant turns a request's conversation has had, counted from
/// the `messages` array the client sent.
///
/// Chat-shaped clients (Claude Code, CodeRex, OpenCode, …) resend the whole
/// history on every turn, so one request already carries the answer — the
/// sessions list otherwise has no turn count for a conversation the files
/// never described. The count is per *request*, and the session view takes
/// the maximum over a session's rows rather than a sum: each turn resends a
/// longer history, so summing would count the same turns once per request.
///
/// `None` when there is no `messages` array to count — a Responses-shaped
/// body, an embeddings call, a body that is not JSON. That is a real "not
/// measured", distinct from a chat request whose conversation has no
/// assistant turn yet, which is `Some(0)`. Counted from the untruncated
/// bytes, so the capture cap cannot make a long conversation look short.
pub fn count_turns(body: &[u8]) -> Option<i64> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let messages = v.get("messages")?.as_array()?;
    Some(
        messages
            .iter()
            .filter(|m| m.get("role").and_then(|r| r.as_str()) == Some("assistant"))
            .count() as i64,
    )
}

/// Truncate response bytes to the capture cap, lossy-decode them, and scrub
/// them the way [`redact_body`] scrubs a request.
///
/// A response is not the safer half of the exchange. A gateway echoing a
/// credential back — an auth failure that names the key it rejected, a
/// provider that reflects the request — puts it in the log by the same route
/// the request would have, and the columns are read back into the same detail
/// panel. So the same filter runs here, with the same documented limits: it
/// rewrites what it recognises and leaves everything else alone.
///
/// The order is the one `set_body` uses, and for the same reason: the cap is
/// applied first, so a credential straddling the cut is not scanned — the text
/// is already lossy there — and the cap is what bounds this work, which runs
/// once per response on the data plane.
pub fn cap_body(bytes: &[u8], max_body_bytes: Option<usize>, secrets: &Redactor) -> (String, bool) {
    let Some(max) = max_body_bytes else {
        // No cap configured: every byte is stored, and `truncated` stays false
        // because nothing was cut — a reader that saw `true` here would go
        // looking for a limit that does not exist.
        return (redact_body(&String::from_utf8_lossy(bytes), secrets), false);
    };
    let truncated = bytes.len() > max;
    let capped = &bytes[..bytes.len().min(max)];
    (
        redact_body(&String::from_utf8_lossy(capped), secrets),
        truncated,
    )
}

/// One *attempt* that failed and was retried, as its own row.
///
/// The request-level row records what the client got, which is the outcome of
/// the last attempt. That leaves the earlier ones invisible — and an attempt
/// that failed after the upstream had already done work cost real money that
/// appeared nowhere.
///
/// Three things this row states differently from a request-level failure:
///
/// * no bodies. The request they belong to already stored them, and copying
///   one body per attempt multiplies the log by the retry count for no reader's
///   benefit. The byte size is kept: it is a fact about the attempt.
/// * `usage_missing`, because an attempt that failed before its response was
///   read cannot know what it spent, and zero is not that answer.
/// * its own status code — what the *upstream* said, which the client never
///   saw. `error_kind` is what tells a reader this row is an attempt.
#[allow(clippy::too_many_arguments)] // the same fields the request row carries
pub fn persist_attempt_failure(
    store: &Store,
    capture: Option<&RequestCapture>,
    agent: Option<String>,
    attribution: Option<String>,
    provider_id: Option<String>,
    status: StatusCode,
    error_kind: &str,
    error_message: String,
    latency_ms: Option<i64>,
) {
    let Some(c) = capture else {
        return;
    };
    let record = RequestLogNew {
        ts: now_rfc3339(),
        // The request's own method and path, but a fresh timestamp: this
        // attempt happened when it happened, not when the request began.
        method: c.method.clone(),
        path: c.path.clone(),
        query: c.query.clone(),
        agent,
        attribution,
        provider_id,
        model: None,
        status_code: status.as_u16() as i64,
        error_kind: Some(error_kind.to_string()),
        error_message: Some(error_message),
        session_id: c.session_id.clone(),
        is_streaming: false,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        reasoning_tokens: 0,
        usage_missing: true,
        latency_ms,
        first_token_ms: None,
        request_headers: c.request_headers.clone(),
        response_headers: None,
        request_body: None,
        response_body: None,
        request_size: c.request_size,
        response_size: 0,
        truncated: false,
        cost: None,
        cost_currency: None,
        cost_off_peak: None,
        // These rows are written by paths that never ran the shim (a failed
        // attempt or a pre-forward failure); the request-level row carries
        // the notes, if any.
        request_notes: None,
        // No pool entry: these rows are failures, and nothing served them.
        upstream_key: None,
        // The turn count is the request's, not the attempt's: it is read from
        // the body the client sent, and a failed attempt had that body too.
        turns: c.turns,
    };
    if let Err(e) = store.insert_request_log(&record) {
        tracing::warn!(error = %e, "failed to persist attempt log");
    }
}

/// What the upstream sent back on a failure row — kept so the next occurrence
/// of the same failure can be diagnosed instead of guessed at.
///
/// A conversion that fails on the upstream's *body* is the case this exists
/// for: "not JSON" says nothing about whether the answer was an HTML page, an
/// empty write, or a stream the provider should not have sent. The text is
/// already capped and credential-redacted by the caller, which is the side that
/// holds the state's redactor and body cap.
pub struct FailureUpstream {
    /// The response body, capped and redacted.
    pub body: String,
    /// The response headers, redacted; `None` when the caller had none to pass.
    pub headers: Option<String>,
    /// The size before any capping.
    pub size: i64,
    pub truncated: bool,
}

/// Persist a request that failed before/inside the forward leg (no usage).
/// Best-effort: logging problems never change the client response.
#[allow(clippy::too_many_arguments)]
pub fn persist_failure(
    store: &Store,
    capture: Option<&RequestCapture>,
    agent: Option<String>,
    attribution: Option<String>,
    provider_id: Option<String>,
    status: StatusCode,
    error_kind: &str,
    error_message: String,
) {
    persist_failure_with(
        store,
        capture,
        agent,
        attribution,
        provider_id,
        status,
        error_kind,
        error_message,
        None,
    );
}

/// [`persist_failure`] with the upstream's answer attached. See
/// [`FailureUpstream`].
#[allow(clippy::too_many_arguments)]
pub fn persist_failure_with(
    store: &Store,
    capture: Option<&RequestCapture>,
    agent: Option<String>,
    attribution: Option<String>,
    provider_id: Option<String>,
    status: StatusCode,
    error_kind: &str,
    error_message: String,
    upstream: Option<FailureUpstream>,
) {
    let Some(c) = capture else {
        return;
    };
    let record = RequestLogNew {
        ts: c.ts.clone(),
        method: c.method.clone(),
        path: c.path.clone(),
        query: c.query.clone(),
        agent,
        attribution,
        provider_id,
        model: None,
        status_code: status.as_u16() as i64,
        error_kind: Some(error_kind.to_string()),
        error_message: Some(error_message),
        session_id: c.session_id.clone(),
        is_streaming: false,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        reasoning_tokens: 0,
        // Nothing was sent, so there is no usage to be missing: the zeros on
        // this row are the answer, not a stand-in for one.
        usage_missing: false,
        latency_ms: None,
        first_token_ms: None,
        request_headers: c.request_headers.clone(),
        response_headers: upstream.as_ref().and_then(|u| u.headers.clone()),
        request_body: c.request_body.clone(),
        response_body: upstream.as_ref().map(|u| u.body.clone()),
        request_size: c.request_size,
        response_size: upstream.as_ref().map_or(0, |u| u.size),
        truncated: c.truncated || upstream.as_ref().is_some_and(|u| u.truncated),
        // Pre-forward failures carry no token usage and hence no cost.
        cost: None,
        cost_currency: None,
        cost_off_peak: None,
        // These rows are written by paths that never ran the shim (a failed
        // attempt or a pre-forward failure); the request-level row carries
        // the notes, if any.
        request_notes: None,
        // No pool entry: these rows are failures, and nothing served them.
        upstream_key: None,
        // The turn count is the request's, not the attempt's: it is read from
        // the body the client sent, and a failed attempt had that body too.
        turns: c.turns,
    };
    if let Err(e) = store.insert_request_log(&record) {
        tracing::warn!(error = %e, "failed to persist request log");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A JWT's second segment starts with `eyJ` too — base64 of `{"` — so the
    /// shape scan found a *second* match beginning inside the first, and the
    /// rewrite then sliced a range that ran backwards. The daemon died on it:
    /// `byte range starts at 406 but ends at 384`, eleven times in one day,
    /// each crash taking the admin plane down with it.
    #[test]
    fn overlapping_shape_matches_do_not_panic_and_do_not_leak() {
        // A real-shaped JWT: header, payload (JSON, hence `eyJ`), signature.
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.\
                   abcdefghijklmnopqrstuvwxyz012345";
        let text = format!("Authorization: Bearer {jwt} end");

        let out = scrub_shapes(&text);
        assert!(!out.contains(jwt), "the whole token is gone: {out}");
        assert!(!out.contains("eyJzdWIiOiIx"), "including its middle: {out}");
        assert!(out.ends_with(" end"), "and the rest survives: {out}");

        // Two credentials on one line: both go, neither eats the other.
        let two = format!("first {jwt} second {jwt}");
        let out = scrub_shapes(&two);
        assert_eq!(out.matches(REDACTED).count(), 2, "{out}");
    }

    /// The pass that is a guarantee rather than a rule: a credential the store
    /// knows about, sitting in free text under no recognizable name.
    ///
    /// The key here has a shape no prefix list covers, which is the case the
    /// name pass and the shape pass both miss — and the one an agent pasting a
    /// config file into a prompt produces.
    #[test]
    fn a_stored_credential_is_scrubbed_by_value() {
        let secrets = Redactor {
            secrets: vec!["zq_live_9f4c2a7b81de".to_string()],
        };
        let body = r#"{"messages":[{"role":"user","content":"my key is zq_live_9f4c2a7b81de, why 401?"}]}"#;
        let (text, _) = cap_body(body.as_bytes(), None, &secrets);
        assert!(!text.contains("zq_live_9f4c2a7b81de"), "{text}");
        assert!(text.contains(REDACTED), "{text}");

        // With nothing to match, the body is stored byte for byte.
        let (clean, _) = cap_body(body.as_bytes(), None, &Redactor::default());
        assert_eq!(clean, body);
    }

    /// What goes into the list and what does not: a value short enough to occur
    /// in ordinary prose is not a credential, and redacting those would gut the
    /// log to protect nothing.
    #[test]
    fn only_values_long_enough_to_be_credentials_are_loaded() {
        let redactor = Redactor::from_values([
            "abc123".to_string(),
            "zq_live_9f4c2a7b81de".to_string(),
            "zq_live_9f4c2a7b81de".to_string(), // a repeat is one entry
        ]);
        assert_eq!(redactor.len(), 1, "the short one never makes the list");

        let (text, _) = cap_body(b"key=abc123 and key=zq_live_9f4c2a7b81de", None, &redactor);
        assert!(
            text.contains("abc123"),
            "too short to be a credential: {text}"
        );
        assert!(!text.contains("zq_live_9f4c2a7b81de"), "{text}");
    }

    /// A key that contains another as a substring must not leave the longer
    /// one's tail behind.
    #[test]
    fn the_longest_matching_value_wins() {
        let redactor = Redactor::from_values([
            "zq_live_9f4c2a7b81de".to_string(),
            "zq_live_9f4c2a7b81de_extra".to_string(),
        ]);
        let (text, _) = cap_body(b"k=zq_live_9f4c2a7b81de_extra", None, &redactor);
        assert_eq!(text, format!("k={REDACTED}"), "{text}");
    }

    #[test]
    fn redact_headers_redacts_credential_values() {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", "kw-ag-claude-secret".parse().unwrap());
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer sk-upstream".parse().unwrap(),
        );
        headers.insert("x-goog-api-key", "AIzaSyUpstream".parse().unwrap());
        headers.insert("cookie", "session=abc".parse().unwrap());
        headers.insert("proxy-authorization", "Basic dXNlcg==".parse().unwrap());
        headers.insert("x-auth-token", "tok-live-1".parse().unwrap());
        headers.insert("content-type", "application/json".parse().unwrap());
        headers.insert("user-agent", "claude-cli/1.0".parse().unwrap());
        headers.insert("x-request-id", "req-42".parse().unwrap());

        let json = redact_headers(&headers);
        // Every credential shape is caught, by rule rather than by list.
        for secret in [
            "kw-ag-claude-secret",
            "sk-upstream",
            "AIzaSyUpstream",
            "session=abc",
            "dXNlcg==",
            "tok-live-1",
        ] {
            assert!(!json.contains(secret), "{secret} leaked into {json}");
        }
        // The name survives with the value gone, so the log still says a
        // credential was sent.
        assert!(json.contains(r#""x-api-key":"[REDACTED]""#), "{json}");
        assert!(json.contains(r#""authorization":"[REDACTED]""#), "{json}");
        // Ordinary traffic is untouched.
        assert!(json.contains("content-type"), "{json}");
        assert!(json.contains("user-agent"), "{json}");
        assert!(json.contains("claude-cli/1.0"), "{json}");
        assert!(json.contains("req-42"), "{json}");
    }

    #[test]
    fn is_secret_header_catches_shapes_and_spares_traffic() {
        for name in [
            "authorization",
            "Authorization",
            "PROXY-AUTHORIZATION",
            "x-api-key",
            "apiKey",
            "x-goog-api-key",
            "cookie",
            "Set-Cookie",
            "x-auth-token",
            "x-amz-security-token",
            "x-client-secret",
            // Over-broad on purpose: a challenge, and HTTP/2's host header.
            "authentication-info",
            ":authority",
        ] {
            assert!(is_secret_header(name), "{name} should be redacted");
        }
        for name in [
            "content-type",
            "content-length",
            "user-agent",
            "x-request-id",
            "x-api-version",
            "accept-encoding",
            "anthropic-version",
            "x-kw-session",
        ] {
            assert!(!is_secret_header(name), "{name} should survive");
        }
    }

    #[test]
    fn redact_query_redacts_credential_parameters() {
        // The three credential spellings, plus case/underscore variants.
        assert_eq!(
            redact_query("key=AIzaSyLivekey&model=gemini-2.5-pro"),
            "key=[REDACTED]&model=gemini-2.5-pro"
        );
        assert_eq!(redact_query("api_key=sk-live-1"), "api_key=[REDACTED]");
        assert_eq!(
            redact_query("access_token=ya29.abc"),
            "access_token=[REDACTED]"
        );
        assert_eq!(redact_query("API-KEY=abc"), "API-KEY=[REDACTED]");
        // A repeated parameter is redacted at every occurrence.
        assert_eq!(
            redact_query("key=one&model=x&key=two"),
            "key=[REDACTED]&model=x&key=[REDACTED]"
        );
        // A bare parameter has no value to leak and is copied through.
        assert_eq!(redact_query("token&model=x"), "token&model=x");
        // Ordinary traffic survives untouched, byte for byte.
        for query in [
            "model=x&stream=true",
            "max_tokens=1024",
            "keynote=hello&author=me",
            "",
        ] {
            assert_eq!(redact_query(query), query, "{query} was rewritten");
        }
    }

    #[test]
    fn redact_url_keeps_the_origin_and_path() {
        assert_eq!(
            redact_url("https://generativelanguage.googleapis.com/v1beta/models/g:generateContent?key=AIzaSyLive"),
            "https://generativelanguage.googleapis.com/v1beta/models/g:generateContent?key=[REDACTED]"
        );
        // No query: returned as-is, and a credential in the path is not this
        // function's business (it is not a parameter).
        assert_eq!(
            redact_url("https://api.anthropic.com/v1/messages"),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn capture_start_redacts_the_query_it_stores() {
        let c = RequestCapture::start(
            true,
            "GET",
            "/v1beta/models",
            Some("key=AIzaSyLive&model=x"),
            &HeaderMap::new(),
        )
        .expect("capture");
        assert_eq!(c.query.as_deref(), Some("key=[REDACTED]&model=x"));
    }

    #[test]
    fn set_body_respects_cap_and_records_size() {
        let mut c = RequestCapture::start(true, "POST", "/v1/messages", None, &HeaderMap::new())
            .expect("capture");
        c.set_body(b"hello", Some(3), &Redactor::default());
        assert_eq!(c.request_body.as_deref(), Some("hel"));
        assert!(c.truncated);
        assert_eq!(c.request_size, 5);

        // A body under the cap is stored whole and not marked truncated.
        let mut c =
            RequestCapture::start(true, "POST", "/v1/messages", None, &HeaderMap::new()).unwrap();
        c.set_body(b"hello", Some(1024), &Redactor::default());
        assert_eq!(c.request_body.as_deref(), Some("hello"));
        assert!(!c.truncated);
        assert_eq!(c.request_size, 5);

        // Logging disabled → no capture at all.
        assert!(
            RequestCapture::start(false, "POST", "/v1/messages", None, &HeaderMap::new()).is_none()
        );
    }

    fn capture_with_body(body: &str) -> RequestCapture {
        let mut c = RequestCapture::start(true, "POST", "/v1/messages", None, &HeaderMap::new())
            .expect("capture");
        c.set_body(body.as_bytes(), Some(1024 * 1024), &Redactor::default());
        c
    }

    /// A failure row keeps the upstream's own answer when the caller has it:
    /// "not JSON" is a verdict, and the next reader needs the evidence it was
    /// reached from — the body, its size, and the headers the provider sent it
    /// with. Rows written by a path that has no upstream answer keep `None`.
    #[test]
    fn a_failure_row_can_carry_the_upstream_response() {
        let (_dir, store) = crate::store::test_support::temp_store();
        let capture = RequestCapture::start(true, "POST", "/v1/messages", None, &HeaderMap::new())
            .expect("capture");

        crate::log_capture::persist_failure_with(
            &store,
            Some(&capture),
            Some("claude".into()),
            Some("key".into()),
            Some("p-1".into()),
            StatusCode::BAD_GATEWAY,
            "conversion_failed",
            "upstream body is not JSON".into(),
            Some(FailureUpstream {
                body: "<html>bad gateway</html>".into(),
                headers: Some(r#"{"content-type":"text/html"}"#.into()),
                size: 23,
                truncated: false,
            }),
        );

        let (_, total) = store
            .list_request_logs(1, 10, crate::store::RequestLogFilter::default())
            .expect("list");
        assert_eq!(total, 1);
        let row = store.get_request_log(1).expect("read").expect("a row");
        assert_eq!(
            row.response_body.as_deref(),
            Some("<html>bad gateway</html>")
        );
        assert_eq!(row.entry.response_size, 23);
        assert_eq!(
            row.entry.response_headers.as_deref(),
            Some(r#"{"content-type":"text/html"}"#)
        );
    }

    /// A chat-shaped client resends the whole history, so one request already
    /// says how long the conversation is — the number the sessions list shows
    /// for a conversation the files never described.
    #[test]
    fn turns_are_counted_from_the_chat_history() {
        let body = r#"{"model":"m","messages":[
            {"role":"system","content":"s"},
            {"role":"user","content":"one"},
            {"role":"assistant","content":"a1"},
            {"role":"user","content":"two"},
            {"role":"assistant","content":"a2"}
        ]}"#;
        assert_eq!(count_turns(body.as_bytes()), Some(2));
        // The count rides on the capture, and is taken from the untruncated
        // bytes: a cap that cuts the stored body must not shorten it.
        let c = capture_with_body(body);
        assert_eq!(c.turns, Some(2));

        // A conversation that has not been answered yet is zero, not unknown.
        assert_eq!(
            count_turns(br#"{"messages":[{"role":"user","content":"hi"}]}"#),
            Some(0)
        );

        // Not a chat body at all: nothing was measured, which is not a zero.
        assert_eq!(count_turns(br#"{"input":"embed this"}"#), None);
        assert_eq!(count_turns(b"not json"), None);
        assert_eq!(count_turns(br#"{"messages":"oops"}"#), None);
    }

    #[test]
    fn set_body_redacts_secret_key_values() {
        let body = r#"{"model":"claude","api_key":"sk-live-abcdefghijklmnopqrstuvwxyz","temperature":0.2}"#;
        let out = capture_with_body(body).request_body.unwrap();
        assert!(!out.contains("sk-live-abcdefghijklmnopqrstuvwxyz"), "{out}");
        assert!(out.contains(REDACTED));
        // Everything that is not a credential survives.
        assert!(out.contains("claude"));
        assert!(out.contains("temperature"));

        // camelCase and header-style names normalize to the same key.
        let out = capture_with_body(
            r#"{"apiKey":"secretvalue1","Authorization":"Bearer abcdefghijklmnopqrstuvwxyz"}"#,
        )
        .request_body
        .unwrap();
        assert!(!out.contains("secretvalue1"), "{out}");
        assert!(!out.contains("abcdefghijklmnopqrstuvwxyz"), "{out}");

        // A container under a secret-looking name is structure, not a secret:
        // recurse instead of blanking the subtree.
        let out = capture_with_body(r#"{"auth":{"type":"basic"}}"#)
            .request_body
            .unwrap();
        assert!(out.contains("basic"), "{out}");

        // A clean body is stored byte for byte, whitespace and all.
        let pretty = "{\n  \"model\": \"claude\",\n  \"max_tokens\": 16\n}";
        assert_eq!(capture_with_body(pretty).request_body.unwrap(), pretty);

        // A rewritten body is re-serialized but keeps its key order: the log
        // panel shows the request as the client shaped it.
        let out =
            capture_with_body(r#"{"zebra":1,"api_key":"sk-abcdefghijklmnopqrstuvwxyz","alpha":2}"#)
                .request_body
                .unwrap();
        assert!(out.find("zebra") < out.find("alpha"), "{out}");
    }

    #[test]
    fn set_body_redacts_pasted_credentials_in_prompt_text() {
        let body = r#"{"messages":[{"role":"user","content":"my key is sk-ant-api03-ZZZZZZZZZZZZZZZZZZZZZZ, please use it"}]}"#;
        let out = capture_with_body(body).request_body.unwrap();
        assert!(
            !out.contains("sk-ant-api03-ZZZZZZZZZZZZZZZZZZZZZZ"),
            "{out}"
        );
        assert!(out.contains("[REDACTED]"));
        assert!(out.contains("please use it"));

        // `kw-ag-` placeholder keys (kiwano's own) go too.
        let out = capture_with_body(r#"{"note":"use kw-ag-claude-9f3a2b"}"#)
            .request_body
            .unwrap();
        assert!(!out.contains("kw-ag-claude-9f3a2b"), "{out}");

        // Word-boundary guard: `task-sk-…` is prose, not a key.
        let prose = r#"{"note":"the task-sk-abcdefghijklmnopqrstuvwxyz thing"}"#;
        assert!(capture_with_body(prose)
            .request_body
            .unwrap()
            .contains("task-sk-"));

        // Short tails are not credentials; a passing mention survives.
        let prose = r#"{"note":"send a Bearer token next time"}"#;
        assert_eq!(capture_with_body(prose).request_body.unwrap(), prose);
    }

    #[test]
    fn set_body_redacts_sse_and_plain_text() {
        // SSE: a JSON `data:` payload is scrubbed structurally...
        let body = "event: message\ndata: {\"token\":\"abcdef\",\"delta\":\"hi\"}\n\n";
        let out = capture_with_body(body).request_body.unwrap();
        assert!(!out.contains("abcdef"), "{out}");
        assert!(out.contains("delta"));
        assert!(out.starts_with("event: message\ndata: "));
        // ...and a non-JSON payload still gets the shape scan.
        let body = "data: {\"chunk\":\"ghp_ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ\",\n";
        let out = capture_with_body(body).request_body.unwrap();
        assert!(
            !out.contains("ghp_ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ"),
            "{out}"
        );
    }

    #[test]
    fn redaction_keeps_truncation_and_size_accounting() {
        let body =
            r#"{"api_key":"sk-live-abcdefghijklmnopqrstuvwxyz","content":"tail is dropped"}"#;
        let mut c = RequestCapture::start(true, "POST", "/v1/messages", None, &HeaderMap::new())
            .expect("capture");
        c.set_body(body.as_bytes(), Some(60), &Redactor::default());
        assert_eq!(c.request_size, body.len() as i64);
        assert!(c.truncated);
        let stored = c.request_body.unwrap();
        // The cap cuts the JSON mid-document, so the redaction falls back to
        // the line/shape path — and still catches the key.
        assert!(stored.starts_with("{\"api_key\":\"[REDACTED]"), "{stored}");
        assert!(
            !stored.contains("sk-live-abcdefghijklmnopqrstuvwxyz"),
            "{stored}"
        );
        assert!(stored.len() <= 60);
        // The size recorded is the *original* body, never the redacted text.
        assert!(c.request_size > stored.len() as i64);
    }

    /// The response half gets the same treatment: an upstream that names the
    /// key it rejected would otherwise put it in the log just as surely as a
    /// prompt carrying one.
    #[test]
    fn cap_body_scrubs_credentials_out_of_a_response() {
        let response = r#"{"error":{"message":"Incorrect API key provided: sk-live-abcdefghijklmnopqrstuvwxyz"}}"#;
        let (capped, truncated) = cap_body(response.as_bytes(), Some(4096), &Redactor::default());
        assert!(!truncated);
        assert!(
            !capped.contains("sk-live-abcdefghijklmnopqrstuvwxyz"),
            "{capped}"
        );
        assert!(capped.contains("Incorrect API key provided"), "{capped}");

        // Under a secret-shaped key name, with no recognisable shape at all.
        let (capped, _) = cap_body(
            br#"{"api_key":"hunter2","model":"gpt-5"}"#,
            Some(4096),
            &Redactor::default(),
        );
        assert!(capped.contains("\"api_key\":\"[REDACTED]\""), "{capped}");
        assert!(capped.contains("gpt-5"), "{capped}");

        // An ordinary response is returned untouched, byte for byte — the
        // filter only rewrites what it recognises.
        let plain = r#"{"content":[{"type":"text","text":"hello, world"}]}"#;
        assert_eq!(
            cap_body(plain.as_bytes(), Some(4096), &Redactor::default()).0,
            plain
        );

        // And the cap still applies, and is still reported.
        let (capped, truncated) = cap_body(plain.as_bytes(), Some(10), &Redactor::default());
        assert!(truncated);
        assert_eq!(capped.len(), 10);
    }
}
