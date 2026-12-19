//! VARQ remote client: the shared path every front door (CLI, web, MCP) uses to
//! reach a VARQ server's `POST /v1/analyze` and decode its envelope into a
//! `RenderedResult`, so remote results render exactly like local ones.

use std::sync::{Once, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;

use varq_core_parse::enrich::{rendered_parse_failure, RenderedResult};
use varq_core_parse::parser::{diagnose, parse, parse_failure_result, ParseError};
use varq_core_parse::tokenize::{
    finalize as finalize_envelope, tokenize, tokenize_pair, tokenize_with_stats, TokenMap,
    TokenizeError,
};
use varq_core_parse::Dialect;

// The equivalence verdict types the CLI/agents deserialize — re-exported so a caller depends only
// on this crate, not `core-parse` directly. The *engine* that computes a verdict stays server-only.
pub use varq_core_parse::equivalence::{
    Assumption, ColumnFacets, ColumnReading, Confidence, EquivalenceVerdict, FacetVerdict, Overall,
    PropertyReport,
};

/// Wire-protocol version. The server ignores unknown fields, so bumping this stays additive.
const PROTOCOL: u8 = 1;

/// Which front door this process is. Sent as the advisory `X-Sqlike-Client` header so the
/// server can break traffic down by client type; it never affects auth or limiting. The web
/// front door is a browser and sets the header itself. Set once at startup via [`set_client`].
#[derive(Clone, Copy)]
pub enum Client {
    Cli,
    Mcp,
}

impl Client {
    /// `SQLIKE_CLIENT=bench` (`env`) marks our own benchmark runs, so the server can count them
    /// separately. Like the rest of the header, it only labels traffic.
    fn header(self, env: Option<&str>) -> &'static str {
        match (env, self) {
            (Some("bench"), _) => "bench",
            (_, Client::Cli) => "cli",
            (_, Client::Mcp) => "mcp",
        }
    }
}

static CLIENT: OnceLock<Client> = OnceLock::new();

/// Record this process's client kind, once, before any request. A binary that never calls this
/// sends no header and the server labels its traffic `unknown`.
pub fn set_client(client: Client) {
    let _ = CLIENT.set(client);
}

/// [`analyze`] returns this when the query holds text the tokenizer cannot hide and `allow_raw`
/// was not set, so the raw SQL was not sent. Callers detect it (downcast) to ask the user before
/// retrying with `allow_raw`, keeping the raw-send decision with the human.
///
/// A query that does not parse is not this case any more (phase PG2): the client produces the
/// same `parse-error` finding the server would, locally, and sends nothing.
#[derive(Debug)]
pub struct RawSendBlocked;

impl std::fmt::Display for RawSendBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "this query holds text that cannot be hidden, and analyzing it would send the raw \
             SQL to the server. Enable raw sending to proceed.",
        )
    }
}

impl std::error::Error for RawSendBlocked {}

#[derive(Serialize)]
struct Request<'a> {
    sql: &'a str,
    schema: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stats: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    explain: Option<&'a str>,
    dialect: Dialect,
    tokenized: bool,
    protocol: u8,
}

/// Analyze `sql` (and optional `schema`) on the server at `url` under `dialect`, returning the
/// same [`RenderedResult`] a local `analyze_with(...).rendered()` would — so the caller's
/// rendering is unchanged. `version`/`summary` in the envelope are server-derived; we ignore them
/// (serde drops unknown fields) and re-emit our own for `--json`.
///
/// The query and schema are **tokenized locally** before they leave the machine (v0.3): the
/// backend sees only opaque structure, and the response is detokenized here with a map that
/// never leaves the process. Unparseable SQL can't be tokenized; only if `allow_raw` is set does
/// it fall back to a **raw** request (for the server's parse-error finding). Otherwise the raw
/// SQL is not sent and [`RawSendBlocked`] is returned — the caller asks the user first.
#[allow(clippy::too_many_arguments)]
pub fn analyze(
    url: &str,
    key: Option<&str>,
    sql: &str,
    schema: Option<&str>,
    stats: Option<&str>,
    explain: Option<&str>,
    dialect: Dialect,
    allow_raw: bool,
) -> Result<RenderedResult> {
    let tok = match tokenize_with_stats(sql, schema, stats, explain, dialect) {
        Ok(tok) => tok,
        // The server would return exactly this finding for a raw send; producing it here means
        // nothing leaves the machine and no consent is needed.
        // The query is rewritten before the schema, so when it parses on its own the error is the
        // schema's, and a finding on the query would place it at the schema's line and column.
        Err(TokenizeError::Parse(e)) => {
            if let Some(schema) = schema.filter(|_| parse(sql, dialect).is_ok()) {
                return Err(did_not_parse(
                    "cannot analyze",
                    "the schema",
                    schema,
                    &e,
                    dialect,
                ));
            }
            return Ok(rendered_parse_failure(&parse_failure_result(
                sql, &e, dialect,
            )));
        }
        // Only text the tokenizer recognized as private and could not place may go raw, and only
        // with consent. A malformed input or an internal failure is an error: sending anything raw
        // because the row counts had a typo would leak a query that tokenizes fine (SH17).
        Err(TokenizeError::Unlocatable(_)) => {
            if !allow_raw {
                return Err(RawSendBlocked.into());
            }
            // Opted in: text the tokenizer cannot hide, sent raw. The stats (real names) match
            // the raw query's real names; a plan is dropped on this path.
            let text = post(url, key, sql, schema, stats, None, dialect, false)?;
            return decode(&text);
        }
        Err(e) => bail!("cannot analyze: {e}"),
    };
    let text = post(
        url,
        key,
        &tok.payload,
        tok.schema_payload.as_deref(),
        tok.stats_payload.as_deref(),
        tok.explain_payload.as_deref(),
        dialect,
        true,
    )?;
    finalize(&text, &tok.map, sql, schema, dialect)
}

/// POST the request body and return the response text, surfacing the server's `{ "error" }`.
#[allow(clippy::too_many_arguments)]
fn post(
    url: &str,
    key: Option<&str>,
    sql: &str,
    schema: Option<&str>,
    stats: Option<&str>,
    explain: Option<&str>,
    dialect: Dialect,
    tokenized: bool,
) -> Result<String> {
    let endpoint = format!("{}/v1/analyze", url.trim_end_matches('/'));
    let body = serde_json::to_string(&Request {
        sql,
        schema,
        stats,
        explain,
        dialect,
        tokenized,
        protocol: PROTOCOL,
    })
    .expect("request serializes");
    send(&endpoint, key, &body, url)
}

/// Longest we will pause for a `Retry-After`. The header is the server's, but a build must not
/// hang on it — past this it is faster to fail with a diagnosis than to wait.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);

/// How long to wait before retrying, or `None` to give up now. Only a rate limit is retried: a
/// 5xx during an outage would just double the load, and a 4xx will fail identically next time.
/// Split out from the request so the policy is testable without a server.
fn retry_wait(status: u16, retry_after: Option<Duration>) -> Option<Duration> {
    (status == 429).then(|| {
        retry_after
            .unwrap_or(Duration::from_secs(1))
            .min(MAX_RETRY_WAIT)
    })
}

/// POST `body` to `endpoint` and return the response text, surfacing the server's `{ "error" }`.
///
/// A rate limit is transient by construction, so one wait-and-retry turns a hard failure into a
/// pause — without it a single 429 mid-run failed everything after it.
/// The hosted API. Any other host gets a one-line notice, since the key goes wherever `url` points.
const HOSTED: &str = "api.sqlike.com";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Above the server's own limits (45 s for an equivalence plus the solver queue, 15 s for an
/// analysis), so a slow answer still arrives and only a hung server is cut off.
const REQUEST_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(120)
};
static OTHER_HOST_NOTICE: Once = Once::new();

/// SH19: plain `http://` carries the bearer key and the payload in the clear, so it is refused
/// except to this machine, where self-hosting and the local preview run.
fn check_server(url: &str, key: Option<&str>) -> Result<()> {
    let uri: ureq::http::Uri = url
        .parse()
        .with_context(|| format!("not a server URL: {url}"))?;
    let host = uri.host().unwrap_or_default();
    let loopback = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
    match uri.scheme_str() {
        Some("https") => {}
        Some("http") if loopback => {}
        Some("http") => bail!(
            "refusing to send to {url}: plain http:// is allowed only to this machine \
             (localhost); use https://"
        ),
        _ => bail!("not a server URL: {url} (expected https://...)"),
    }
    if host != HOSTED {
        let with_key = if key.is_some() {
            ", with your API key"
        } else {
            ""
        };
        OTHER_HOST_NOTICE
            .call_once(|| eprintln!("sqlike: sending to {host}{with_key}, not to {HOSTED}"));
    }
    Ok(())
}

fn send(endpoint: &str, key: Option<&str>, body: &str, url: &str) -> Result<String> {
    check_server(url, key)?;
    let (mut status, retry_after, mut text) = send_once(endpoint, key, body, url)?;
    if let Some(wait) = retry_wait(status, retry_after) {
        std::thread::sleep(wait);
        (status, _, text) = send_once(endpoint, key, body, url)?;
    }

    if status != 200 {
        let msg = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_owned))
            .unwrap_or(text);
        if status == 429 {
            bail!(
                "sqlike server rate limit reached: {msg}. Set SQLIKE_API_KEY, or send fewer \
                 queries at once."
            );
        }
        bail!("server returned {status}: {msg}");
    }
    Ok(text)
}

/// One POST: the status, the `Retry-After` the server asked for, and the body.
fn send_once(
    endpoint: &str,
    key: Option<&str>,
    body: &str,
    url: &str,
) -> Result<(u16, Option<Duration>, String)> {
    // Don't turn a 4xx/5xx into a transport error — we want to read the server's
    // `{ "error": … }` body and surface its message.
    let mut req = ureq::post(endpoint)
        .config()
        .http_status_as_error(false)
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(REQUEST_TIMEOUT))
        .build()
        .header("Content-Type", "application/json");
    if let Some(client) = CLIENT.get() {
        let env = std::env::var("SQLIKE_CLIENT").ok();
        req = req.header("X-Sqlike-Client", client.header(env.as_deref()));
    }
    if let Some(k) = key {
        req = req.header("Authorization", &format!("Bearer {k}"));
    }

    let mut resp = req
        .send(body)
        .with_context(|| format!("could not reach sqlike server at {url}"))?;

    let status = resp.status().as_u16();
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let text = resp
        .body_mut()
        .read_to_string()
        .context("reading server response")?;
    Ok((status, retry_after, text))
}

/// `{what}: {culprit} did not parse.` with the analyzer's diagnosis of `text`.
fn did_not_parse(
    what: &str,
    culprit: &str,
    text: &str,
    e: &ParseError,
    dialect: Dialect,
) -> anyhow::Error {
    let d = diagnose(text, e, dialect);
    let detail = d.detail.map(|t| format!(" {t}")).unwrap_or_default();
    anyhow!("{what}: {culprit} did not parse. {}{detail}", d.headline)
}

#[derive(Serialize)]
struct DiffRequest<'a> {
    sql_a: &'a str,
    sql_b: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema: Option<&'a str>,
    dialect: Dialect,
    columns: ColumnReading,
    tokenized: bool,
    /// The pair was tokenized with every integer written one way, so two different integer
    /// stand-ins are two different values (UR19); an older client does not say so.
    canonical_numbers: bool,
    /// Sort, grouping and `DISTINCT ON` keys reach the server as written, so a bare integer there is
    /// a position the user wrote, never a folded `1 + 1` (PO1); an older client does not say so.
    keys_as_written: bool,
    /// Every two different strings of the pair differ under any collation, so two different string
    /// stand-ins are two different strings (UR19e). The one thing said of the strings themselves.
    distinct_strings: bool,
    /// Every interval the pair writes as text is one the engine reads, so a hidden interval is the
    /// same as itself (UR19f). The length and any unit in the text stay hidden.
    valid_intervals: bool,
    /// This client decodes the `exact_float_sums` premise and shows it (FL3); an older client
    /// fails on a premise it does not know, so the server sends it only when asked.
    exact_float_sums: bool,
    protocol: u8,
}

/// Compare two queries on the server at `url`, returning the per-property [`EquivalenceVerdict`].
///
/// Both queries are tokenized under **one shared map** before they leave the machine (so a table
/// named in both lines up, and the backend sees only opaque structure). A query that doesn't parse
/// **can't be compared** — that's invalid input, surfaced as an error, not a `Undecided` verdict
/// and not a raw fallback (equivalence has no parse-*finding* to return, unlike `analyze`).
pub fn diff(
    url: &str,
    key: Option<&str>,
    sql_a: &str,
    sql_b: &str,
    schema: Option<&str>,
    dialect: Dialect,
    columns: ColumnReading,
) -> Result<EquivalenceVerdict> {
    let pair = tokenize_pair(sql_a, sql_b, schema, dialect).map_err(|_| {
        // Name the query, and when it did not parse, say why: the same diagnosis the analyzer
        // gives, so a mistake is named and a construct we do not support is placed on us.
        // Each text alone: tokenizing a query with the schema reports the schema's error as the
        // query's.
        let parts = [
            ("the schema", schema),
            ("the first query", Some(sql_a)),
            ("the second query", Some(sql_b)),
        ];
        let Some((culprit, sql, err)) = parts.into_iter().find_map(|(name, text)| {
            let text = text?;
            tokenize(text, None, dialect).err().map(|e| (name, text, e))
        }) else {
            return anyhow!("cannot compare: the pair could not be tokenized together");
        };
        match err {
            TokenizeError::Parse(e) => did_not_parse("cannot compare", culprit, sql, &e, dialect),
            _ => anyhow!("cannot compare: {culprit} holds text that cannot be hidden"),
        }
    })?;
    let endpoint = format!("{}/v1/equivalence", url.trim_end_matches('/'));
    let body = serde_json::to_string(&DiffRequest {
        sql_a: &pair.payload_a,
        sql_b: &pair.payload_b,
        schema: pair.schema_payload.as_deref(),
        dialect,
        columns,
        tokenized: true,
        canonical_numbers: true,
        keys_as_written: true,
        distinct_strings: pair.distinct_strings,
        valid_intervals: pair.valid_intervals,
        exact_float_sums: true,
        protocol: PROTOCOL,
    })
    .expect("request serializes");
    let text = send(&endpoint, key, &body, url)?;
    // The token-bearing detail this used to anticipate is here: a bounded `Differs` carries a
    // counterexample database whose table and column names are tokens, and only this client holds
    // the map. Without this the CLI prints — and an agent reads — `t3 x1: c7=3`.
    let text = varq_core_parse::tokenize::detokenize(&text, &pair.map)
        .context("detokenizing equivalence verdict")?;
    let verdict = serde_json::from_str(&text).context("decoding equivalence verdict")?;
    // OS1: the server returned a row for each order the hidden integers can stand in, and the
    // values are readable only here.
    let verdict = varq_core_parse::order_case::resolve(verdict);
    // FL2: the server saw stand-ins for the literals, and a row that separates two groupings of
    // float arithmetic depends on their values. Only this side can look for it.
    Ok(varq_core_parse::float_witness::refine(
        verdict, sql_a, sql_b, schema, dialect,
    ))
}

/// Decode a raw (non-tokenized) envelope straight into a `RenderedResult` (unknown
/// `version`/`summary` fields are ignored).
fn decode(envelope_json: &str) -> Result<RenderedResult> {
    serde_json::from_str(envelope_json).context("decoding server response")
}

/// Detokenize a tokenized envelope and rebuild the typo suggestions the server couldn't
/// (Decision 6), via the shared `core-parse` finalize so CLI and web behave identically.
fn finalize(
    envelope_json: &str,
    map: &TokenMap,
    sql: &str,
    schema: Option<&str>,
    dialect: Dialect,
) -> Result<RenderedResult> {
    let json = finalize_envelope(envelope_json, map, sql, schema, dialect)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("finalizing server response")?;
    decode(&json)
}

