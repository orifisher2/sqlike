//! Privacy tokenizer (v0.3): rewrite a SQL string (and optional schema) into an opaque but
//! still-parseable, still-analyzable form — identifiers become stable tokens, literals become
//! value-free typed/shaped sentinels — plus a **client-only** map to put the real names back.
//!
//! Lexical, not semantic: it works on `sqlparser`'s token stream (positions + identifier /
//! keyword / literal classification), so it needs no analysis engine and preserves the original
//! text verbatim except at the spans it replaces.

use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::collation;
use crate::dialect::Dialect;
use crate::model::aggregates::aggregate_somewhere;
use crate::model::expr::VOLATILE_FNS;
use crate::model::name::Name;
use crate::model::translate::unit_field;
use crate::model::ty::is_public_type_name;
use path::{PathShape, PATH_READERS, READER_ARGS};

mod algebra;
mod detok;
mod finalize;
mod fold;
mod intervals;
mod path;
mod schema;
mod unwalked;
pub use detok::detokenize;
pub use finalize::finalize;

/// Opaque identifier token prefix — a valid SQL identifier, distinctive enough that it won't
/// false-match ordinary words when detokenizing rule messages.
const PREFIX: &str = "vqt";

/// Built-in function names kept verbatim (the analysis reads them). Reserved-word functions
/// (`COUNT`, `CAST`, …) are already kept as keywords; this list is the *non-keyword* built-ins.
const BUILTINS: &[&str] = &[
    "lower",
    "upper",
    "trim",
    "length",
    "char_length",
    "octet_length",
    "substr",
    "substring",
    "coalesce",
    "nullif",
    "ifnull",
    "nvl",
    "greatest",
    "least",
    "abs",
    "round",
    "ceil",
    "ceiling",
    "floor",
    "mod",
    "power",
    "sqrt",
    "concat",
    "concat_ws",
    "replace",
    "split_part",
    "position",
    "strpos",
    "now",
    "date_trunc",
    "date_part",
    "to_char",
    "to_date",
    "to_timestamp",
    "extract",
    "string_agg",
    "array_agg",
    "json_agg",
    "jsonb_agg",
    "row_number",
    "rank",
    "dense_rank",
    "ntile",
    "lag",
    "lead",
    "first_value",
    "last_value",
    "regexp_replace",
    "regexp_matches",
    "unnest",
    "generate_series",
    "random",
    "rand",
    // Reserved-word aggregates. sqlparser lexes these as keywords, but in function-call position
    // they still surface as identifiers the collector would tokenize — and the analysis reads the
    // name to recognize an aggregate, so they must survive verbatim. (Not user data.)
    "count",
    "sum",
    "avg",
    "min",
    "max",
];

#[derive(Debug)]
pub enum TokenizeError {
    /// The input did not parse. Carries the parser's structured error so the client can produce
    /// the same `parse-error` finding the server would, locally, and send nothing.
    Parse(crate::parser::ParseError),
    /// A name or value the tokenizer recognized as private but could not place in the source, so
    /// it could not be replaced. Tokenizing fails rather than copying it into the payload: an
    /// un-rewritten node is a leak, and the whole point of this module is that there aren't any.
    Unlocatable(&'static str),
    /// An input other than the SQL is malformed (`stats` that is not a JSON map of table to row
    /// count). Reported as an input error, never a reason to send anything raw (SH17).
    Input(String),
    Internal(String),
}

impl std::fmt::Display for TokenizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenizeError::Parse(m) => write!(f, "tokenize: cannot parse input: {m}"),
            TokenizeError::Unlocatable(what) => write!(
                f,
                "tokenize: cannot privately rewrite {what} in this query, so it was not sent"
            ),
            TokenizeError::Input(m) => write!(f, "{m}"),
            TokenizeError::Internal(m) => write!(f, "tokenize: {m}"),
        }
    }
}
impl std::error::Error for TokenizeError {}

/// The result of [`tokenize`]: the opaque payload(s) for the wire, and the client-only map.
pub struct Tokenized {
    pub payload: String,
    pub schema_payload: Option<String>,
    /// Tokenized table-statistics JSON (`{token: row_count}`), keyed by the same identifier tokens
    /// as the payload so the server matches stats to tokenized tables. `None` when no stats given.
    pub stats_payload: Option<String>,
    /// Tokenized structured `Plan` JSON, its identifiers replaced by the payload's tokens (and
    /// literals dropped), so the server sharpens findings without seeing real names. `None` when no
    /// plan was given or it didn't parse.
    pub explain_payload: Option<String>,
    pub map: TokenMap,
}

/// The privacy boundary — never serialized to the wire. Maps every placeholder (identifier token
/// **and** literal sentinel) back to its original source text, and remaps payload spans to
/// original-text spans. Holds the query's original and payload text (both client-side already) so
/// 1-based line/col spans convert through byte offsets.
#[derive(Default)]
pub struct TokenMap {
    replacements: HashMap<String, String>,
    original: String,
    payload: String,
    /// Contiguous segments of the **query** payload: (tok range ↔ original range), for span remap.
    segments: Vec<Segment>,
}

struct Segment {
    tok_start: usize,
    tok_end: usize,
    orig_start: usize,
    orig_end: usize,
}

impl Segment {
    fn unchanged(&self) -> bool {
        self.tok_end - self.tok_start == self.orig_end - self.orig_start
    }
}

/// Accessors used by the [`detok`] submodule — keep `TokenMap`'s fields private to this module.
impl TokenMap {
    fn replacements(&self) -> &HashMap<String, String> {
        &self.replacements
    }
    fn has_spans(&self) -> bool {
        !self.segments.is_empty()
    }
    fn original(&self) -> &str {
        &self.original
    }
    fn payload(&self) -> &str {
        &self.payload
    }

    /// Map a payload byte offset to the corresponding original byte offset through the segments.
    fn payload_byte_to_orig(&self, pb: usize) -> usize {
        for seg in &self.segments {
            if pb >= seg.tok_start && pb <= seg.tok_end {
                return if seg.unchanged() {
                    seg.orig_start + (pb - seg.tok_start)
                } else if pb == seg.tok_start {
                    seg.orig_start
                } else {
                    seg.orig_end
                };
            }
        }
        self.original.len()
    }
}

/// Literal sentinels start here so they never collide with the small integers rewrites introduce
/// (`SELECT 1`, `LIMIT 1`); detok only restores recorded sentinels, but a high base keeps an
/// introduced `1` from ever looking like one.
const LIT_BASE: usize = 8_000_000;

/// Per-request token assignment. Identifiers are **consistent** (same name → same token, so joins
/// and correlations still analyze) and shared by query + schema; literals are **per-occurrence
/// distinct** (so value-equality across the query is never revealed) and recorded so the real
/// value can be restored in a `fix`. Both go in one `replacements` map keyed by placeholder text.
#[derive(Default)]
struct Assigner {
    name_to_token: HashMap<String, String>,
    replacements: HashMap<String, String>,
    /// Each name's spellings other than its normalized form, by token, in first-seen order: the
    /// position picks the token's case variant.
    spellings: HashMap<String, Vec<String>>,
    next_ident: usize,
    next_lit: usize,
    /// When `Some`, literals are **value-consistent**: the same source value gets the same
    /// sentinel (keyed by source text + shape). Used by [`tokenize_pair`] so a literal-bearing
    /// predicate compares equal across the two queries. `None` (the default) keeps literals
    /// per-occurrence distinct — the privacy default that hides value-equality within a query.
    lit_consistency: Option<HashMap<(String, String), String>>,
}

impl Assigner {
    /// An assigner that gives equal literal values equal sentinels (equivalence pair mode).
    fn with_consistent_literals() -> Self {
        Assigner {
            lit_consistency: Some(HashMap::new()),
            ..Default::default()
        }
    }

    /// The token for `name`. One per name the engine reads as one, restoring to the normalized
    /// form, which is how the engine prints a name it folded. An unquoted name spelled another way
    /// (`Users` for `users`) gets the token in another letter case: the engine folds it to the same
    /// name, and it restores to that exact spelling.
    fn token_for(&mut self, name: &Name) -> String {
        let normalized = name.normalized();
        let key = name_key(&name.text, name.quoted);
        let base = match self.name_to_token.get(&key) {
            Some(t) => t.clone(),
            None => {
                let t = format!("{PREFIX}{}", self.next_ident);
                self.next_ident += 1;
                self.name_to_token.insert(key, t.clone());
                self.replacements.insert(t.clone(), normalized.clone());
                t
            }
        };
        if name.text == normalized {
            return base;
        }
        let seen = self.spellings.entry(base.clone()).or_default();
        let k = match seen.iter().position(|s| *s == name.text) {
            Some(i) => i + 1,
            None => {
                seen.push(name.text.clone());
                seen.len()
            }
        };
        // The prefix's letters give seven variants; an eighth spelling of one name is sent as the
        // plain token and shows the normalized form, which only changes how it is displayed.
        if k >= 1 << PREFIX.len() {
            return base;
        }
        let variant: String = base
            .char_indices()
            .map(|(i, c)| {
                if i < PREFIX.len() && k & (1 << i) != 0 {
                    c.to_ascii_uppercase()
                } else {
                    c
                }
            })
            .collect();
        self.replacements
            .entry(variant.clone())
            .or_insert_with(|| name.text.clone());
        variant
    }

    /// Like [`Self::token_for`] but renders a path sentinel, and keys on the shape as well as the
    /// name so two paths of different kinds never collapse onto one token.
    fn path_for(&mut self, key: String, original: &str, shape: PathShape) -> String {
        let key = format!("{}|{key}", shape.tag());
        if let Some(t) = self.name_to_token.get(&key) {
            return t.clone();
        }
        let rendered = shape.render(self.next_ident);
        self.next_ident += 1;
        let token = format!("'{rendered}'");
        self.name_to_token.insert(key, token.clone());
        // Keyed on the **bare** path, not the quoted form. The payload quotes it, but everything
        // downstream — a remedy's prose, a `CREATE TABLE … AS SELECT` example — names it bare, and a
        // bare key restores both (replacing inside `'…'` still yields the quoted original).
        self.replacements.insert(rendered, original.to_string());
        token
    }

    /// An interval's string with each number a numeric sentinel and each unit word as written, so
    /// the engine reads an interval rather than an opaque string (UR1, F). In `diff` the whole
    /// string stays a sentinel: the equalizer compares sentinel numbers as if they were the values
    /// (UR19), and an opaque interval only makes a pair undecided.
    fn interval_for(&mut self, source: &str) -> String {
        let plain = LitShape::Str {
            lead: false,
            trail: false,
            has_wild: false,
        };
        if self.lit_consistency.is_some() {
            return self.literal_for(source, plain);
        }
        let text = source.trim_matches('\'');
        let words: Vec<String> = text
            .split_whitespace()
            .map(|w| {
                if w.bytes().all(|b| b.is_ascii_digit()) {
                    self.literal_for(w, LitShape::Int)
                } else {
                    w.to_string()
                }
            })
            .collect();
        format!("'{}'", words.join(" "))
    }

    /// Whether the strings hidden as a bare `'vqsN'` are two or more and all differ under every
    /// collation. A string spelled `E'a'` keeps its quote here, which is not plain text, so two
    /// spellings of one value never pass.
    fn strings_definitely_differ(&self) -> bool {
        let plain = LitShape::Str {
            lead: false,
            trail: false,
            has_wild: false,
        }
        .tag();
        let strings: Vec<&str> = self
            .lit_consistency
            .iter()
            .flatten()
            .filter(|((_, shape), _)| *shape == plain)
            .map(|((source, _), _)| source.trim_matches('\''))
            .collect();
        strings.len() > 1 && collation::all_text_definitely_ne(strings)
    }

    fn literal_for(&mut self, source: &str, shape: LitShape) -> String {
        let key = (source.to_string(), shape.tag());
        if let Some(seen) = &self.lit_consistency {
            if let Some(s) = seen.get(&key) {
                return s.clone();
            }
        }
        let sentinel = shape.render(self.next_lit);
        self.next_lit += 1;
        // A path sentinel is keyed **bare**, without its quotes, for the same reason
        // `path_for` does it: the payload quotes the path, but everything downstream — an advice
        // subject, a remedy's prose — names it bare, and replacing the bare form inside `'…'` still
        // restores the quoted original. Keying the quoted form left `partition filter on
        // vqp0/k0=v0/*.parquet` in front of users, which is what end-to-end testing the shipped
        // binary turned up.
        let (from, to) = match shape {
            LitShape::Path(_) => (
                sentinel.trim_matches('\'').to_string(),
                source.trim_matches('\'').to_string(),
            ),
            _ => (sentinel.clone(), source.to_string()),
        };
        self.replacements.insert(from, to);
        if let Some(seen) = &mut self.lit_consistency {
            seen.insert(key, sentinel.clone());
        }
        sentinel
    }
}

/// What kind of value-free sentinel a literal renders to — preserving only the analysis-relevant
/// type (int vs decimal), LIKE-wildcard shape, and date shape, never the value. Strings whose
/// every character is a wildcard/escape (`'%'`, `''`) carry no private content and are kept
/// verbatim (see [`literal_raw`]), so they never reach this enum.
enum LitShape {
    Int,
    Decimal,
    /// A `YYYY-MM-DD` date-shaped string. Rendered date-shaped so `timestamp-compared-to-date`
    /// and `between-timestamp-date-bounds` still fire (reveals only that the value is a date).
    DateStr,
    /// A string with private content. `has_wild` records whether it holds any `%`/`_`/`\` so
    /// `like-without-wildcard` doesn't false-fire when the wildcard is interior.
    Str {
        lead: bool,
        trail: bool,
        has_wild: bool,
    },
    /// A file path in a reader's argument list. See [`PathShape`] for the three facts it keeps.
    Path(PathShape),
}

impl LitShape {
    /// A stable discriminant for value-consistent literal keying — same source text under the
    /// same shape (int/decimal/like-wildcard) is the same literal.
    fn tag(&self) -> String {
        match self {
            LitShape::Int => "i".into(),
            LitShape::Decimal => "d".into(),
            LitShape::DateStr => "dt".into(),
            LitShape::Str {
                lead,
                trail,
                has_wild,
            } => format!("s{}{}{}", *lead as u8, *trail as u8, *has_wild as u8),
            LitShape::Path(p) => p.tag(),
        }
    }

    fn render(&self, n: usize) -> String {
        match self {
            LitShape::Path(p) => format!("'{}'", p.render(n)),
            LitShape::Int => (LIT_BASE + n).to_string(),
            LitShape::Decimal => format!("{}.0", LIT_BASE + n),
            LitShape::DateStr => {
                let d = format!("{:08}", n % 100_000_000);
                format!("'{}-{}-{}'", &d[0..4], &d[4..6], &d[6..8])
            }
            LitShape::Str {
                lead,
                trail,
                has_wild,
            } => {
                let l = if *lead { "%" } else { "" };
                let t = if *trail { "%" } else { "" };
                // A wildcard that isn't at either end still has to show up, or a pattern like
                // `'a%b'` would look wildcard-free after tokenization.
                let mid = if *has_wild && !lead && !trail {
                    "%"
                } else {
                    ""
                };
                format!("'{l}vqs{n}{mid}{t}'")
            }
        }
    }
}

/// A `YYYY-MM-DD`-shaped string (digits with `-` at positions 4 and 7). Mirrors the check in the
/// `timestamp-compared-to-date` / `between-timestamp-date-bounds` rules.
fn is_date_shaped(s: &str) -> bool {
    s.len() == 10
        && s.as_bytes().iter().enumerate().all(|(i, &b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
}

/// Tokenize `sql` (and optional `schema`) under `dialect`. The query and schema share one token
/// assignment, so `users.email` in the query and `CREATE TABLE users(email …)` line up.
pub fn tokenize(
    sql: &str,
    schema: Option<&str>,
    dialect: Dialect,
) -> Result<Tokenized, TokenizeError> {
    tokenize_with_stats(sql, schema, None, None, dialect)
}

/// Like [`tokenize`] but also tokenizing a table-statistics JSON map `{"table": row_count}` and a
/// Postgres `EXPLAIN (FORMAT JSON)` plan — both keyed by the same identifier tokens as the payload,
/// so the server matches stats to tables and sharpens findings without ever seeing real names.
pub fn tokenize_with_stats(
    sql: &str,
    schema: Option<&str>,
    stats: Option<&str>,
    explain: Option<&str>,
    dialect: Dialect,
) -> Result<Tokenized, TokenizeError> {
    let mut a = Assigner::default();
    let (payload, segments) = rewrite(sql, dialect, &mut a)?;
    let schema_payload = match schema {
        Some(s) => Some(schema::rewrite_schema(s, dialect, &mut a)?),
        None => None,
    };
    let stats_payload = match stats {
        Some(s) => Some(tokenize_stats_keys(s, &a)?),
        None => None,
    };
    let explain_payload = explain.and_then(|e| tokenize_plan(e, &a, dialect));
    Ok(Tokenized {
        map: TokenMap {
            replacements: a.replacements,
            original: sql.to_string(),
            payload: payload.clone(),
            segments,
        },
        payload,
        schema_payload,
        stats_payload,
        explain_payload,
    })
}

/// The result of [`tokenize_pair`]: both query payloads and the client-only map. Used by the
/// equivalence path — two queries tokenized under **one** assigner, so a name shared by both
/// (e.g. `users`) gets the **same** token in each payload (else structural comparison would see
/// two different tables). The map is `replacements`-only (no span segments): a pair has two
/// source texts, so span remap is deferred to when the comparator emits span-bearing detail.
pub struct TokenizedPair {
    pub payload_a: String,
    pub payload_b: String,
    pub schema_payload: Option<String>,
    /// Whether any two different strings of the two queries differ under every collation. The
    /// server is told this one fact about them, so it can prove a pair that rests on it.
    pub distinct_strings: bool,
    /// Whether every interval the pair writes as text is one the engine reads (UR19f). Told to the
    /// server as one yes or no, so it can compare a hidden interval with itself.
    pub valid_intervals: bool,
    pub map: TokenMap,
}

/// Tokenize two queries (and an optional shared schema) under one shared assignment, for
/// equivalence comparison. Both resolve against the same schema — comparing queries over
/// *different* schemas is ill-posed (see `docs/phase-e2-two-query-contract.md`).
///
/// Literals are **value-consistent across the pair** (unlike the per-occurrence-distinct default),
/// so a literal-bearing predicate compares equal in both queries — otherwise Tier-1 *and* Tier-2
/// would fail on the common literal-bearing case. Privacy tradeoff, scoped to the equivalence
/// path: the server learns which literal positions *share a value* (within and across the pair),
/// never the values, and both queries are the caller's own (`docs/phase-e3-*` §literal finding).
pub fn tokenize_pair(
    sql_a: &str,
    sql_b: &str,
    schema: Option<&str>,
    dialect: Dialect,
) -> Result<TokenizedPair, TokenizeError> {
    let mut a = Assigner::with_consistent_literals();
    // On the real values, before they are hidden: the server can then match two comparisons
    // that mean the same thing by their stand-ins alone (UR19, step 4).
    let (sql_a, sql_b) = algebra::canonical(sql_a, sql_b, schema, dialect);
    let sql_a = fold::fold(&sql_a, schema, dialect);
    let sql_b = fold::fold(&sql_b, schema, dialect);
    let (payload_a, _) = rewrite(&sql_a, dialect, &mut a)?;
    let (payload_b, _) = rewrite(&sql_b, dialect, &mut a)?;
    let distinct_strings = a.strings_definitely_differ();
    let valid_intervals = intervals::valid([&sql_a, &sql_b], dialect);
    let schema_payload = match schema {
        Some(s) => Some(schema::rewrite_schema(s, dialect, &mut a)?),
        None => None,
    };
    Ok(TokenizedPair {
        payload_a,
        payload_b,
        schema_payload,
        distinct_strings,
        valid_intervals,
        map: TokenMap {
            replacements: a.replacements,
            ..Default::default()
        },
    })
}

#[cfg(test)]
mod pair_tests {
    use super::*;

    #[test]
    fn shares_tokens_across_queries() {
        // `users` in both queries → the same token in both payloads (shared assigner).
        let p = tokenize_pair(
            "SELECT id FROM users",
            "SELECT name FROM users",
            None,
            Dialect::Postgres,
        )
        .unwrap();
        assert!(!p.payload_a.contains("users") && !p.payload_b.contains("users"));
        assert_eq!(
            p.payload_a.rsplit(' ').next(),
            p.payload_b.rsplit(' ').next(),
            "shared table token must match: a=`{}` b=`{}`",
            p.payload_a,
            p.payload_b
        );
    }

    /// The one fact a client tells of its strings, and only when every two of them pass.
    #[test]
    fn strings_are_called_distinct_only_when_all_are_plainly_different() {
        let distinct = |values: &str| {
            let a = format!("SELECT a FROM t WHERE x IN ({values})");
            tokenize_pair(&a, "SELECT a FROM t", None, Dialect::Postgres)
                .unwrap()
                .distinct_strings
        };
        for yes in ["'a', 'b'", "'a', 'b', 'a'", "'foreign table', 'table'"] {
            assert!(distinct(yes), "{yes}");
        }
        for no in [
            "'a'",               // nothing to compare, so nothing is said
            "'a', E'a'",         // two spellings of one value
            "'a', 'A'",          // case
            "'a', 'a '",         // padding
            "'ab', 'a b'",       // a space a collation may ignore
            "'a-b', 'c'",        // punctuation
            "'a', 'b', 'é'",     // an accent
            "'a', 'b', 'it''s'", // one that fails fails the pair
        ] {
            assert!(!distinct(no), "{no}");
        }
    }

    /// A pattern, a date and the schema's own strings are not values the server compares this way.
    #[test]
    fn only_the_queries_plain_strings_decide_it() {
        let p = tokenize_pair(
            "SELECT a FROM t WHERE x = 'a' AND y LIKE '%a-b%' AND d = '2020-01-01'",
            "SELECT a FROM t WHERE x = 'b'",
            Some("CREATE TABLE t (x text CHECK (x IN ('a', 'A', 'no-go')))"),
            Dialect::Postgres,
        )
        .unwrap();
        assert!(p.distinct_strings);
    }

    #[test]
    fn identical_literal_free_queries_are_byte_identical() {
        let p = tokenize_pair(
            "SELECT a FROM t",
            "SELECT a FROM t",
            None,
            Dialect::Postgres,
        )
        .unwrap();
        assert_eq!(p.payload_a, p.payload_b);
    }

    #[test]
    fn equal_literals_are_consistent_across_the_pair() {
        // Value-consistent literals (equivalence mode): the same source value gets the same
        // sentinel in both payloads, so a literal-bearing predicate compares equal.
        let p = tokenize_pair(
            "SELECT a FROM t WHERE x = 5",
            "SELECT a FROM t WHERE x = 5",
            None,
            Dialect::Postgres,
        )
        .unwrap();
        assert_eq!(p.payload_a, p.payload_b);
        assert!(
            !p.payload_a.contains("= 5"),
            "literal not tokenized: {}",
            p.payload_a
        );
    }

    #[test]
    fn different_literal_values_get_different_sentinels() {
        let p = tokenize_pair(
            "SELECT a FROM t WHERE x = 5",
            "SELECT a FROM t WHERE x = 6",
            None,
            Dialect::Postgres,
        )
        .unwrap();
        assert_ne!(p.payload_a, p.payload_b);
    }
}

/// Tokenize a stats map's table-name keys with the same tokens as the payload, dropping tables the
/// query/schema never mentioned (they have no token and are irrelevant to its advice).
fn tokenize_stats_keys(stats_json: &str, a: &Assigner) -> Result<String, TokenizeError> {
    let raw: HashMap<String, u64> = serde_json::from_str(stats_json).map_err(|e| {
        TokenizeError::Input(format!(
            "the stats are not a JSON map of table name to row count: {e}"
        ))
    })?;
    let tokenized: HashMap<&str, u64> = raw
        .iter()
        .filter_map(|(name, &count)| {
            a.name_to_token
                .get(&name_key(name, false))
                .map(|t| (t.as_str(), count))
        })
        .collect();
    serde_json::to_string(&tokenized).map_err(|e| TokenizeError::Internal(e.to_string()))
}

/// Tokenize a Postgres `EXPLAIN (FORMAT JSON)` plan: parse it, replace every identifier with the
/// query's token, and serialize the structured [`Plan`]. Literals in the plan's condition strings
/// are dropped at parse time (only column *names* survive), and the index name is dropped (the
/// verdict uses the served columns, not the name) — so nothing but query-derived tokens travels.
/// `None` if the plan doesn't parse (the caller simply sends no plan).
fn tokenize_plan(explain_json: &str, a: &Assigner, dialect: Dialect) -> Option<String> {
    let mut plan = crate::plan::Plan::from_explain(explain_json, dialect).ok()?;
    tokenize_plan_node(&mut plan.root, a);
    serde_json::to_string(&plan).ok()
}

fn tokenize_plan_node(node: &mut crate::plan::PlanNode, a: &Assigner) {
    let tok = |n: &Name| token_of(a, n);
    node.relation = node.relation.as_ref().and_then(tok);
    node.alias = node.alias.as_ref().and_then(tok);
    node.index_keys = node.index_keys.iter().filter_map(tok).collect();
    node.filtered = node.filtered.iter().filter_map(tok).collect();
    if let Some(crate::plan::Access::IndexScan { index }) = &mut node.access {
        *index = None; // the index name is a real identifier the verdict doesn't need
    }
    for child in &mut node.children {
        tokenize_plan_node(child, a);
    }
}

/// The token an identifier was assigned during tokenization, or `None` if the query never used it
/// (a plan referencing something outside the query — drop it rather than leak a real name).
fn token_of(a: &Assigner, n: &Name) -> Option<Name> {
    a.name_to_token
        .get(&name_key(&n.text, n.quoted))
        .map(|t| Name::new(t.clone(), false))
}

/// The token as the payload writes it: in the user's own quotes, so a fix the server writes keeps
/// a quoted name quoted. A single-quoted name stays bare, since `'vqt0'` would read as a string.
fn quoted(token: &str, quote: Option<char>) -> String {
    match quote {
        Some('[') => format!("[{token}]"),
        Some(q @ ('"' | '`')) => format!("{q}{token}{q}"),
        _ => token.to_string(),
    }
}

/// The key a name is tokenized under: the engine's own comparison form, so two spellings the
/// engine reads as one name (`"users"` and `users`) share a token, and no others do. Keying on the
/// quoting instead sent an ORM's `"users"` and the schema's `users` as two tables (UR1, A).
fn name_key(text: &str, quoted: bool) -> String {
    format!("n:{}", Name::new(text, quoted).normalized())
}

/// One token's planned edit: replace the original byte range with `replacement`.
struct Edit {
    start: usize,
    end: usize,
    replacement: String,
    /// The replacement is a literal sentinel, the only string the payload check lets through.
    sentinel: bool,
}

/// A collected occurrence before its token is assigned (assignment is deferred to source order).
struct Raw {
    start: usize,
    end: usize,
    kind: Kind,
}

enum Kind {
    Ident {
        name: Name,
        quote: Option<char>,
    },
    Literal {
        source: String,
        shape: LitShape,
    },
    /// A quoted path used *as a relation* (`FROM 'events.parquet'`). An identifier by parse, a file
    /// by meaning — so it renders as a path sentinel rather than a table token, or every file rule
    /// would see a base table on the hosted path.
    Path {
        key: String,
        value: String,
        shape: PathShape,
    },
    /// An `INTERVAL` string in the engine's vocabulary (UR1, D4): units kept, numbers hidden.
    Interval {
        source: String,
    },
    /// A comment, replaced by the whitespace that keeps the lines intact.
    Erased(&'static str),
}

fn rewrite(
    sql: &str,
    dialect: Dialect,
    a: &mut Assigner,
) -> Result<(String, Vec<Segment>), TokenizeError> {
    let stmts = crate::parser::parse(sql, dialect).map_err(TokenizeError::Parse)?;
    let json = serde_json::to_value(&stmts).map_err(|e| TokenizeError::Internal(e.to_string()))?;

    let lines = Lines::of(sql);
    let mut raw: Vec<Raw> = Vec::new();
    let mut unplaced: Vec<(Kind, String)> = Vec::new();
    collect(
        &json,
        sql,
        &lines,
        &mut raw,
        &mut unplaced,
        Flags::default(),
    )?;
    // Before placement, so a comment holding a node's exact text is already claimed and the node
    // is placed at its real occurrence.
    raw.extend(unwalked::comments(sql, dialect, &lines)?);
    place_unplaced(sql, &mut raw, unplaced)?;
    // Last, so it takes only the strings nothing else claimed.
    let leftovers = unwalked::strings(sql, dialect, &lines, &raw)?;
    raw.extend(leftovers);
    raw.sort_by_key(|r| r.start);
    raw.dedup_by_key(|r| r.start);
    // Assign tokens in source order (left to right) so numbering is stable and readable; the
    // shared `Assigner` keeps the query's idents numbered before the schema's.
    let edits: Vec<Edit> = raw
        .into_iter()
        .map(|r| Edit {
            start: r.start,
            end: r.end,
            // A double-quoted token is one too: MySQL's lexer reads `"vqt0"` as a string even
            // where the parser reads a name, and the final check must know this one is ours.
            sentinel: matches!(
                r.kind,
                Kind::Literal { .. }
                    | Kind::Interval { .. }
                    | Kind::Path { .. }
                    | Kind::Ident {
                        quote: Some('"'),
                        ..
                    }
            ),
            replacement: match r.kind {
                Kind::Ident { name, quote } => quoted(&a.token_for(&name), quote),
                Kind::Literal { source, shape } => a.literal_for(&source, shape),
                Kind::Interval { source } => a.interval_for(&source),
                Kind::Path { key, value, shape } => a.path_for(key, &value, shape),
                Kind::Erased(keep) => keep.to_string(),
            },
        })
        .collect();

    // Build the payload + the contiguous tok↔orig segment map.
    let mut payload = String::with_capacity(sql.len());
    let mut segments = Vec::new();
    let mut sentinels = Vec::new();
    let mut cursor = 0usize;
    for e in &edits {
        // Overlapping edits would leave part of the inner one's source text in the payload, so
        // this fails rather than skipping. Nothing produces overlaps today — spans are deduped by
        // start — but "skip it" is the same silent-leak shape this module now refuses.
        if e.start < cursor {
            return Err(TokenizeError::Unlocatable("overlapping names"));
        }
        if e.start > cursor {
            let tok_start = payload.len();
            payload.push_str(&sql[cursor..e.start]);
            segments.push(Segment {
                tok_start,
                tok_end: payload.len(),
                orig_start: cursor,
                orig_end: e.start,
            });
        }
        let tok_start = payload.len();
        payload.push_str(&e.replacement);
        if e.sentinel {
            sentinels.push((tok_start, payload.len()));
        }
        segments.push(Segment {
            tok_start,
            tok_end: payload.len(),
            orig_start: e.start,
            orig_end: e.end,
        });
        cursor = e.end;
    }
    if cursor < sql.len() {
        let tok_start = payload.len();
        payload.push_str(&sql[cursor..]);
        segments.push(Segment {
            tok_start,
            tok_end: payload.len(),
            orig_start: cursor,
            orig_end: sql.len(),
        });
    }
    unwalked::check(&payload, dialect, &sentinels)?;
    Ok((payload, segments))
}

/// Walk the serialized AST, collecting one edit per `Ident` (→ token) and per literal `Value`
/// (→ sentinel). Idents/literals are leaf nodes, so a generic walk catches them in every
/// position — select list, WHERE, aliases, CTE names, DDL columns — without enumerating AST types.
///
/// `keep_nums` marks a **control** context (`LIMIT`/`OFFSET`/`FETCH`/`TOP`): numbers there are
/// query *shape*, not user data, and rules read their magnitude (e.g. `offset-pagination`'s
/// 1000-row bound), so they're left verbatim — keeping them both analysis-faithful and private.
fn collect(
    v: &Value,
    sql: &str,
    lines: &Lines,
    raw: &mut Vec<Raw>,
    unplaced: &mut Vec<(Kind, String)>,
    flags: Flags,
) -> Result<(), TokenizeError> {
    match v {
        Value::Object(o) => {
            match ident_raw(o, sql, lines, flags).or_else(|| literal_raw(o, sql, lines, flags)) {
                Found::At(r) => {
                    raw.push(r);
                    return Ok(());
                }
                Found::Unplaced { kind, needle } => {
                    unplaced.push((kind, needle));
                    return Ok(());
                }
                Found::Unlocatable(what) => return Err(TokenizeError::Unlocatable(what)),
                Found::No => {}
            }
            let reader = is_reader_relation(o);
            for (k, val) in o {
                // A sort key that is a bare integer is a column position: query structure, not data,
                // and the positional rewrite needs it to name the column. Only the key itself; a
                // number anywhere inside a key expression is still hidden.
                if k == "expr" && o.contains_key("options") && is_ordinal(val) {
                    continue;
                }
                if k == "name" && is_keyword_function(o) {
                    continue;
                }
                // MySQL's `@@session.sql_mode` is one system variable written as two names; the
                // second is engine vocabulary too.
                if k == "CompoundIdentifier" && is_system_variable(val) {
                    continue;
                }
                if k == "group_by" {
                    if let Some([keys, mods]) = val
                        .get("Expressions")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                    {
                        for key in keys
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter(|x| !is_ordinal(x))
                        {
                            collect(key, sql, lines, raw, unplaced, flags)?;
                        }
                        collect(mods, sql, lines, raw, unplaced, flags)?;
                        continue;
                    }
                }
                // `DISTINCT ON (2)` is a position too, on both engines that have it (PO1).
                if let Some(keys) = val.get("On").filter(|_| k == "distinct") {
                    for key in keys
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|x| !is_ordinal(x))
                    {
                        collect(key, sql, lines, raw, unplaced, flags)?;
                    }
                    continue;
                }
                let mut f = flags;
                f.keep_nums |= matches!(
                    k.as_str(),
                    "limit" | "offset" | "fetch" | "limit_by" | "top"
                );
                f.reader_args |= reader && k == "args";
                // A call's name is a list of `Identifier` wrappers; the flag holds through them only.
                // An interval's string sits under one `Value` wrapper, like a name's `Identifier`.
                f.interval = (k == "value" && o.contains_key("leading_field"))
                    || (flags.interval && k == "Value");
                f.function_name = (k == "name" && o.contains_key("uses_odbc_syntax"))
                    || (flags.function_name && k == "Identifier");
                // `DataType::Custom` serializes as an array; the other `Custom` variants (an
                // `EXTRACT` part, an index type) hold a single ident.
                f.type_name |= k == "Custom" && val.is_array();
                collect(val, sql, lines, raw, unplaced, f)?;
            }
        }
        Value::Array(arr) => {
            for x in arr {
                collect(x, sql, lines, raw, unplaced, flags)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Function names the rules or the equivalence prover read that are not in [`BUILTINS`]. The
/// `divergence` test calls the rules' ones, so a name a rule starts reading without being listed
/// here shows up as a difference. One the prover starts reading unlisted costs proofs through a
/// client, never a wrong verdict (UR19e step 1).
const READ_FUNCTIONS: &[&str] = &[
    "btrim",
    "character_length",
    "cume_dist",
    "curdate",
    "getdate",
    "grouping",
    "isnull",
    "lpad",
    "ltrim",
    "nth_value",
    "percent_rank",
    "repeat",
    "rpad",
    "rtrim",
    "strftime",
    "year",
];

/// A name the engine reads when it is called: every engine's aggregates, the volatile functions,
/// and [`READ_FUNCTIONS`]. Kept only in call position (UR1, D1): `stddev(x)` is engine vocabulary,
/// while a column named `variance` is the user's.
fn is_engine_function(name: &str) -> bool {
    aggregate_somewhere(name)
        || VOLATILE_FNS.contains(&name)
        || READ_FUNCTIONS.contains(&name)
        // A built-in some engine lacks, which `check` reports there (VA2). Kept only in call
        // position, so a column of the same name stays hidden.
        || crate::functions::ported(name)
        // Grouping keywords that the MySQL and SQLite grammars read as calls; `check` reports them
        // on the engines that refuse them (VA3).
        || matches!(name, "rollup" | "cube")
}

/// The functions SQL writes without parentheses. sqlparser reads each as a `Function` with no
/// argument list, and masking the name made the server read a column (UR1, B).
const KEYWORD_FUNCTIONS: &[&str] = &[
    "current_date",
    "current_time",
    "current_timestamp",
    "localtime",
    "localtimestamp",
    "current_catalog",
    "current_user",
    "session_user",
    "user",
];

/// A function called without parentheses whose name is one of [`KEYWORD_FUNCTIONS`]. The shape
/// alone is not enough: `CALL my_proc` is the same object, and its name is the user's.
fn is_keyword_function(o: &Map<String, Value>) -> bool {
    let [name] = o
        .get("name")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
    else {
        return false;
    };
    o.contains_key("uses_odbc_syntax")
        && o.get("args").and_then(Value::as_str) == Some("None")
        && name.get("Identifier").is_some_and(|i| {
            i.get("quote_style").is_some_and(Value::is_null)
                && i.get("value")
                    .and_then(Value::as_str)
                    .is_some_and(|v| KEYWORD_FUNCTIONS.contains(&v.to_ascii_lowercase().as_str()))
        })
}

/// Interval text the engine reads as an interval (D4): a bare count (`INTERVAL '3' MONTH`), or counts
/// each followed by a unit [`unit_field`] knows (`'1 year 2 months'`). Anything else stays a sentinel.
fn is_interval_text(text: &str) -> bool {
    let count = |w: &str| !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit());
    let words: Vec<&str> = text.split_whitespace().collect();
    match words.as_slice() {
        [n] => count(n),
        _ => {
            words.len().is_multiple_of(2)
                && words
                    .chunks(2)
                    .all(|p| count(p[0]) && unit_field(p[1]).is_some())
        }
    }
}

/// A bare integer literal, which as a whole `ORDER BY`, `GROUP BY` or `DISTINCT ON` key is a column
/// position.
fn is_ordinal(v: &Value) -> bool {
    v.get("Value")
        .and_then(|x| x.get("value"))
        .and_then(|x| x.get("Number"))
        .and_then(|n| n.get(0))
        .and_then(Value::as_str)
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// A `Table` relation whose name is one of [`PATH_READERS`] and which carries an argument list.
fn is_reader_relation(o: &Map<String, Value>) -> bool {
    let Some(name) = o.get("name").and_then(Value::as_array) else {
        return false;
    };
    o.get("args").is_some_and(|a| !a.is_null())
        && name.iter().any(|n| {
            n.get("Identifier")
                .and_then(|i| i.get("value"))
                .and_then(Value::as_str)
                .is_some_and(|v| PATH_READERS.contains(&v.to_ascii_lowercase().as_str()))
        })
}

/// Place the nodes sqlparser gave no span, by finding their exact quoted form in a source range no
/// other node claimed. Deterministic (left to right) and **fails closed**: a node with no unclaimed
/// occurrence is an error, never a copy-through.
fn place_unplaced(
    sql: &str,
    raw: &mut Vec<Raw>,
    unplaced: Vec<(Kind, String)>,
) -> Result<(), TokenizeError> {
    for (kind, needle) in unplaced {
        let mut from = 0;
        let at = loop {
            let Some(i) = sql.get(from..).and_then(|s| s.find(&needle)) else {
                break None;
            };
            let (start, end) = (from + i, from + i + needle.len());
            if !raw.iter().any(|r| start < r.end && r.start < end) {
                break Some((start, end));
            }
            from = start + 1;
        };
        let Some((start, end)) = at else {
            return Err(TokenizeError::Unlocatable("an identifier"));
        };
        raw.push(Raw { start, end, kind });
    }
    Ok(())
}

/// Context carried down the AST walk: which positions change how a node is treated.
#[derive(Clone, Copy, Default)]
struct Flags {
    /// Inside `LIMIT`/`OFFSET`/`FETCH`/`TOP` — a bound is structure, not data, so keep the number.
    keep_nums: bool,
    /// Inside a `PATH_READERS` argument list, the one position where a string is known to be a file
    /// path and a bare name is known to be an option keyword.
    reader_args: bool,
    /// Inside a type name the parser did not recognize (`DataType::Custom`): a built-in type name
    /// there (`[nvarchar]`, PostGIS's `geometry`) is public vocabulary, while a type the user
    /// declared is not.
    type_name: bool,
    /// The name of a function call, where [`is_engine_function`] names are kept (D1).
    function_name: bool,
    /// The string of an `INTERVAL` literal, whose units the engine reads (D4).
    interval: bool,
}

/// What a walked AST object turned out to be. The three states matter because two of them look
/// alike and mean opposite things: a node that isn't private is skipped, and a node that *is*
/// private but can't be placed in the source must abort — copying it through is the leak.
enum Found {
    /// Not a private node. Keep walking into it.
    No,
    At(Raw),
    /// Private and recognized, but sqlparser gave it no usable span — yet its exact quoted form is
    /// still findable in the source. [`place_unplaced`] resolves it against the ranges no other
    /// node claimed.
    Unplaced {
        kind: Kind,
        needle: String,
    },
    /// Private, but no usable source span. Carries what it was, for the error message.
    Unlocatable(&'static str),
}

impl Found {
    fn or_else(self, f: impl FnOnce() -> Found) -> Found {
        match self {
            Found::No => f(),
            found => found,
        }
    }
}

/// An `Ident` serializes as `{ value: String, quote_style: <char|null>, span }` — its fingerprint.
fn ident_raw(o: &Map<String, Value>, sql: &str, lines: &Lines, flags: Flags) -> Found {
    let Some((kind, span, needle)) = private_ident(o, flags) else {
        return Found::No;
    };
    if let Some((start, end)) = span_bytes(span, sql, lines) {
        // `@x`, a variable or a SQL Server parameter: the `@` is syntax and stays, so the server
        // still reads a variable; the name after it is private. Case-folded, as the engines read
        // it (phase AT, D4).
        if let Kind::Ident { name, quote: None } = &kind {
            if let Some(rest) = name.text.strip_prefix('@') {
                return Found::At(Raw {
                    start: start + 1,
                    end,
                    kind: Kind::Ident {
                        name: Name::new(rest, false),
                        quote: None,
                    },
                });
            }
        }
        return Found::At(Raw { start, end, kind });
    }
    // A quoted string used as a relation (`FROM 'events.parquet'`) comes back with an empty span,
    // so it cannot be placed the normal way. DD0c made that fail closed rather than copy the path
    // through; this places it by its exact quoted form instead.
    match needle {
        Some(needle) => Found::Unplaced { kind, needle },
        None => Found::Unlocatable("an identifier"),
    }
}

fn is_system_variable(parts: &Value) -> bool {
    parts
        .get(0)
        .filter(|p| p.get("quote_style").is_none_or(Value::is_null))
        .and_then(|p| p.get("value"))
        .and_then(Value::as_str)
        .is_some_and(|v| v.starts_with("@@"))
}

/// The ident and its span if it carries private data, `None` if it is not an ident or is one of
/// the names deliberately kept verbatim.
fn private_ident(o: &Map<String, Value>, flags: Flags) -> Option<(Kind, &Value, Option<String>)> {
    let value = o.get("value")?.as_str()?;
    if o.len() > 3 {
        return None;
    }
    let span = o.get("span")?;
    let quote = o
        .get("quote_style")
        .and_then(Value::as_str)
        .and_then(|q| q.chars().next());
    let quoted = quote.is_some();
    let lower = value.to_ascii_lowercase();
    if flags.type_name && is_public_type_name(&lower) {
        return None;
    }
    if !quoted && flags.function_name && is_engine_function(&lower) {
        return None;
    }
    if !quoted && BUILTINS.contains(&lower.as_str()) {
        return None; // a built-in function name — the analysis reads it, keep
    }
    // A reader's own name is engine vocabulary, and the analysis cannot tell a Parquet read from a
    // CSV read without it.
    if !quoted && PATH_READERS.contains(&lower.as_str()) {
        return None;
    }
    // An option keyword, kept only *here*: `READER_ARGS` in `BUILTINS` would keep a column named
    // `header` verbatim everywhere, which is the leak this module exists to prevent.
    if !quoted && flags.reader_args && READER_ARGS.contains(&lower.as_str()) {
        return None;
    }
    // Reserved value-keywords carry no private data — keep them verbatim so analysis can read
    // them (equals-null, `CASE … ELSE NULL`, …). `Value::Null` in particular serializes its value
    // as the bare string `"Null"`, which otherwise looks exactly like an unquoted identifier.
    if !quoted && matches!(lower.as_str(), "null" | "true" | "false" | "default") {
        return None;
    }
    // A system variable (`@@ROWCOUNT`) is engine vocabulary: no user can create one (phase AT, D2).
    if !quoted && value.starts_with("@@") {
        return None;
    }
    let key = name_key(value, quoted);
    // The exact source form, for `place_unplaced` — only a quoted ident can be re-found this way,
    // and only a quoted one ever loses its span.
    let needle = quote.map(|q| {
        let doubled = format!("{q}{q}");
        format!("{q}{}{q}", value.replace(q, &doubled))
    });
    // Quoted *and* path-shaped is the `FROM 'file'` relation. Treating it as a path rather than a
    // table is what lets a file rule see a file on the hosted path; a table someone genuinely named
    // `a/b.parquet` reveals the same three facts and nothing more.
    if let Some(shape) = quote.and_then(|_| PathShape::of(value)) {
        return Some((
            Kind::Path {
                key,
                value: value.to_string(),
                shape,
            },
            span,
            needle,
        ));
    }
    Some((
        Kind::Ident {
            name: Name::new(value, quoted),
            quote,
        },
        span,
        needle,
    ))
}

/// A literal serializes as `ValueWithSpan { value: Value, span }` — `value` is an object whose
/// single key is the variant (`Number`, `SingleQuotedString`, …). Booleans/NULL/placeholders
/// carry no private value and are kept.
fn literal_raw(o: &Map<String, Value>, sql: &str, lines: &Lines, flags: Flags) -> Found {
    let Some((kind, inner, span)) = private_literal(o, flags.keep_nums) else {
        return Found::No;
    };
    // Unlike an ident, deciding whether this literal is *kept* verbatim (`0`/`1`, a bare `'%'`)
    // needs its source text, which needs the span — so an unplaceable literal aborts even where
    // it might have turned out to be one of the kept ones. Literals carry a span by construction
    // (`ValueWithSpan`), so this is the theoretical branch; the identifier one is the real one.
    let Some((start, end)) = span_bytes(span, sql, lines) else {
        return Found::Unlocatable("a literal value");
    };
    let Some(source) = sql.get(start..end) else {
        return Found::Unlocatable("a literal value");
    };
    // `0`/`1` are low-entropy structural constants (existence tests like `count(*) > 0`, the
    // `THEN 1 ELSE 0` count idiom, boolean flags) — shape, not data. Keeping them verbatim lets
    // value-dependent rules survive tokenization, and reveals essentially nothing private.
    if kind == "Number" && matches!(source, "0" | "1") {
        return Found::No;
    }
    if kind == "Placeholder" {
        return placeholder_raw(source, start, end);
    }
    let shape = match kind.as_str() {
        "Number" if source.contains('.') || source.contains(['e', 'E']) => LitShape::Decimal,
        "Number" => LitShape::Int,
        k if k.contains("String") || k.contains("Literal") => {
            // Dollar-quoted and quote-delimited strings serialize as objects holding `value`. An
            // empty read here once looked wildcard-only and kept the whole string verbatim.
            let Some(v) = inner
                .as_str()
                .or_else(|| inner.get("value").and_then(Value::as_str))
            else {
                return Found::Unlocatable("a string value");
            };
            if flags.interval && is_interval_text(v) {
                return Found::At(Raw {
                    start,
                    end,
                    kind: Kind::Interval {
                        source: source.to_string(),
                    },
                });
            }
            // Only inside a reader's argument list (decision 1). A path-shaped string in a `WHERE`
            // is just a string, and there is no rule that would read its shape — so nothing is
            // revealed about it.
            if let Some(p) = flags.reader_args.then(|| PathShape::of(v)).flatten() {
                LitShape::Path(p)
            } else if is_date_shaped(v) {
                LitShape::DateStr
            } else if v.chars().all(|c| matches!(c, '%' | '_' | '\\')) {
                // Only wildcards/escapes (or empty) — no private content, so keep it verbatim
                // (this is what lets `like-all-wildcards` still see `'%'`).
                return Found::No;
            } else {
                LitShape::Str {
                    lead: v.starts_with(['%', '_']),
                    trail: v.ends_with(['%', '_']),
                    has_wild: v.contains(['%', '_', '\\']),
                }
            }
        }
        _ => return Found::No,
    };
    Found::At(Raw {
        start,
        end,
        kind: Kind::Literal {
            source: source.to_string(),
            shape,
        },
    })
}

/// A named placeholder (`:email`, `@email`, `$email`) names something private, so the name is
/// tokenized like an identifier: one token per name, the sigil kept, so `:email` used twice stays
/// one parameter and comes back named (SH20). A position (`$1`, `?`, `?2`) is query structure and
/// stays as written.
fn placeholder_raw(source: &str, start: usize, end: usize) -> Found {
    let Some(name) = source.strip_prefix([':', '@', '$']) else {
        return Found::No;
    };
    if name.is_empty() || name.bytes().all(|b| b.is_ascii_digit()) {
        return Found::No;
    }
    Found::At(Raw {
        start: start + 1,
        end,
        kind: Kind::Ident {
            name: Name::new(name, true),
            quote: None,
        },
    })
}

/// The literal's variant name, its payload, and its span — `None` if this isn't a literal or is a
/// control bound kept verbatim.
fn private_literal(o: &Map<String, Value>, keep_nums: bool) -> Option<(&String, &Value, &Value)> {
    if o.len() != 2 {
        return None;
    }
    let (kind, inner) = o.get("value")?.as_object()?.iter().next()?;
    if keep_nums && kind == "Number" {
        return None; // a control bound (LIMIT/OFFSET/…) — shape, not data; keep verbatim
    }
    Some((kind, inner, o.get("span")?))
}

/// Read a serialized `Span` (`{start:{line,column}, end:{…}}`) as a byte range in `sql`.
fn span_bytes(span: &Value, sql: &str, lines: &Lines) -> Option<(usize, usize)> {
    let loc = |k: &str| -> Option<usize> {
        let p = span.get(k)?;
        Some(lines.byte_at(sql, p.get("line")?.as_u64()?, p.get("column")?.as_u64()?))
    };
    let (start, end) = (loc("start")?, loc("end")?);
    (start < end && end <= sql.len()).then_some((start, end))
}

/// Line starts, plus whether each line is pure ASCII.
///
/// The flag is what keeps span lookup O(1). sqlparser reports a span as (line, column) with the
/// column counting **characters**, so turning one into a byte offset means walking that many chars
/// from the line start — O(column) per span. On a single-line query (what a log or an ORM emits)
/// every token then scans from byte 0, which makes tokenizing quadratic in query size: a 200 KB
/// one-liner took 23.8 s against 291 ms for the same tokens spread over lines. On an ASCII line the
/// column *is* the byte offset, so the walk is only needed for lines holding multi-byte characters.
pub(super) struct Lines {
    starts: Vec<usize>,
    ascii: Vec<bool>,
}

impl Lines {
    pub(super) fn of(s: &str) -> Self {
        let mut starts = vec![0usize];
        for (i, b) in s.bytes().enumerate() {
            if b == b'\n' {
                starts.push(i + 1);
            }
        }
        let ascii = (0..starts.len())
            .map(|i| s[starts[i]..line_end(s, &starts, i)].is_ascii())
            .collect();
        Self { starts, ascii }
    }

    /// 1-based (line, col) → byte offset in `s` (col counts chars, UTF-8 safe).
    pub(super) fn byte_at(&self, s: &str, line: u64, column: u64) -> usize {
        let i = (line.max(1) as usize - 1).min(self.starts.len() - 1);
        let base = self.starts[i];
        let col = column.max(1) as usize - 1;
        // Only *inside* an ASCII line does `base + col` agree with the walk: a column past the
        // line end runs on into the following lines, which may hold anything.
        if self.ascii[i] && col <= line_end(s, &self.starts, i) - base {
            return base + col;
        }
        s[base..]
            .char_indices()
            .nth(col)
            .map_or(s.len(), |(j, _)| base + j)
    }

    /// byte offset → 1-based (line, col) in `s`.
    pub(super) fn loc_at(&self, s: &str, byte: usize) -> (u64, u64) {
        let byte = byte.min(s.len());
        let i = self.starts.partition_point(|&p| p <= byte) - 1;
        let base = self.starts[i];
        let col = if self.ascii[i] {
            byte - base
        } else {
            s[base..byte].chars().count()
        };
        (i as u64 + 1, col as u64 + 1)
    }
}

/// Byte index just past line `i`'s content, excluding its newline.
fn line_end(s: &str, starts: &[usize], i: usize) -> usize {
    starts.get(i + 1).map_or(s.len(), |&next| next - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fail-closed, branch 1 of 2: **a private node with nothing to search for.**
    ///
    /// An identifier with no usable span and no quote character cannot be placed by span *or* by
    /// source text, so tokenizing fails rather than copying it through. That is DD0c's guarantee.
    /// The quoted file source was the only shape ever observed to reach it, and DD5b places that —
    /// so no query drives this any more, and an untested branch is one a later refactor deletes as
    /// dead code, bringing the leak back silently. Hence a test that drives it directly.
    ///
    /// Not proven unreachable, only unobserved: nothing in DD0c's 23-position probe or the dogfood
    /// corpus produces an unquoted identifier with an empty span. The branch stays for that reason.
    /// A column position in `ORDER BY` or `GROUP BY` is query structure, so it is kept: without it
    /// the positional rewrite saw `ORDER BY 8000004` and could not name the column. A number inside
    /// a key expression, or in an `IN` list under `GROUP BY`, is still a value and still hidden.
    #[test]
    fn sort_and_group_positions_are_kept_and_values_are_not() {
        let t = tokenize(
            "SELECT a, b FROM t GROUP BY 1, 2, a IN (5, 6) ORDER BY 2 DESC, a + 7",
            None,
            Dialect::Postgres,
        )
        .expect("tokenizes");
        assert!(t.payload.contains("GROUP BY 1, 2, "), "{}", t.payload);
        assert!(t.payload.contains("ORDER BY 2 DESC, "), "{}", t.payload);
        for value in ["5", "6", "7"] {
            assert!(!t.payload.contains(value), "{value} leaked: {}", t.payload);
        }
    }

    /// `DISTINCT ON (2)` is a position as well (PO1); a join's `ON` is not a key list, and its
    /// values stay hidden.
    #[test]
    fn distinct_on_positions_are_kept_and_values_are_not() {
        let t = tokenize(
            "SELECT DISTINCT ON (2, a + 7) a, b FROM t JOIN u ON t.a = u.a AND u.b > 5",
            None,
            Dialect::Postgres,
        )
        .expect("tokenizes");
        assert!(t.payload.contains("DISTINCT ON (2, "), "{}", t.payload);
        for value in ["5", "7"] {
            assert!(!t.payload.contains(value), "{value} leaked: {}", t.payload);
        }
    }

    #[test]
    fn a_node_with_no_span_and_no_quotes_fails_closed() {
        // An `Ident` as the tokenizer sees it: unquoted, and with the empty span sqlparser hands
        // out for a node it cannot locate.
        let node: Value = serde_json::from_str(
            r#"{"value":"secret","quote_style":null,
                "span":{"start":{"line":0,"column":0},"end":{"line":0,"column":0}}}"#,
        )
        .expect("fixture parses");
        let (mut raw, mut unplaced) = (Vec::new(), Vec::new());
        let err = collect(
            &node,
            "SELECT secret FROM t",
            &Lines::of("SELECT secret FROM t"),
            &mut raw,
            &mut unplaced,
            Flags::default(),
        );
        assert!(
            matches!(err, Err(TokenizeError::Unlocatable("an identifier"))),
            "an unplaceable private node must refuse, not pass through"
        );
        assert!(raw.is_empty() && unplaced.is_empty());
    }

    /// Fail-closed, branch 2 of 2: **a search key that matches nowhere unclaimed.**
    ///
    /// [`place_unplaced`] finds a node by its exact quoted form. When every occurrence is already
    /// claimed by another node — or there is none — it errors rather than guessing at some other
    /// range, which would rewrite the wrong bytes.
    #[test]
    fn an_unfindable_needle_fails_closed() {
        let sql = "SELECT a FROM t";
        let mut raw = Vec::new();
        let kind = Kind::Ident {
            name: Name::new("nope", true),
            quote: Some('\''),
        };
        let err = place_unplaced(sql, &mut raw, vec![(kind, "'nope'".into())]);
        assert!(matches!(err, Err(TokenizeError::Unlocatable(_))));
        assert!(raw.is_empty(), "nothing may be placed on a failed lookup");
    }

    /// Two identical paths in one query take two different ranges rather than colliding on the
    /// first match — the case that makes a naive "find the text" placement wrong.
    #[test]
    fn repeated_paths_take_distinct_ranges() {
        let sql = "SELECT * FROM 'a.parquet' JOIN 'a.parquet' ON true";
        let mut raw = Vec::new();
        let needle = "'a.parquet'".to_string();
        let kind = || Kind::Ident {
            name: Name::new("a.parquet", true),
            quote: Some('\''),
        };
        place_unplaced(
            sql,
            &mut raw,
            vec![(kind(), needle.clone()), (kind(), needle)],
        )
        .expect("both place");
        assert_eq!(raw.len(), 2);
        assert_ne!(raw[0].start, raw[1].start);
    }

    fn pg(sql: &str) -> Tokenized {
        tokenize(sql, None, Dialect::Postgres).unwrap()
    }

    #[test]
    fn plan_tokenizes_identifiers_and_drops_literals() {
        use crate::plan::{Plan, Verdict};
        let mut a = Assigner::default();
        rewrite(
            "SELECT * FROM users WHERE status = 'active'",
            Dialect::Postgres,
            &mut a,
        )
        .unwrap();

        let explain = r#"[{"Plan":{"Node Type":"Seq Scan","Relation Name":"users",
            "Filter":"(status = 'active'::text)","Actual Rows":5000000}}]"#;
        let payload = tokenize_plan(explain, &a, Dialect::Postgres).unwrap();

        for leaked in ["users", "status", "active"] {
            assert!(!payload.contains(leaked), "leaked {leaked}: {payload}");
        }

        // The tokenized plan deserializes and its verdict matches on the query's tokens.
        let plan: Plan = serde_json::from_str(&payload).unwrap();
        let table = a.name_to_token.get("n:users").unwrap();
        let column = a.name_to_token.get("n:status").unwrap();
        assert_eq!(
            plan.verdict(table, None, column),
            Verdict::Confirm {
                actual_rows: Some(5000000)
            }
        );
    }

    #[test]
    fn null_keyword_is_kept_verbatim() {
        // `Value::Null` serializes as the bare string "Null" — it must be kept, not tokenized as
        // an identifier, else `= NULL` / `ELSE NULL` go opaque and NULL-aware analysis dies on the
        // wire (the shipped `equals-null` rule, and equivalence normalization).
        for sql in [
            "SELECT id FROM t WHERE note = NULL",
            "SELECT COALESCE(a, NULL) FROM t",
            "SELECT CASE WHEN a > 0 THEN 1 ELSE NULL END FROM t",
        ] {
            let t = pg(sql);
            assert!(t.payload.contains("NULL"), "NULL dropped: {}", t.payload);
        }
    }

    #[test]
    fn identifiers_tokenize_keywords_and_builtins_stay() {
        let t = pg("SELECT lower(email) FROM users WHERE id = 42");
        assert!(t.payload.starts_with("SELECT lower("), "{}", t.payload);
        for kw in ["SELECT", "FROM", "WHERE", "lower"] {
            assert!(t.payload.contains(kw), "{kw} dropped: {}", t.payload);
        }
        for leaked in ["email", "users", "id", "42"] {
            assert!(
                !t.payload.contains(leaked),
                "leaked {leaked}: {}",
                t.payload
            );
        }
        assert!(t.payload.contains("vqt"), "no tokens: {}", t.payload);
        // 42 → a high-base integer sentinel (never the small ints rewrites introduce)
        assert!(
            t.payload.contains(&LIT_BASE.to_string()),
            "no number sentinel: {}",
            t.payload
        );
    }

    /// A built-in some engine lacks stays in call position, so the server can report it there
    /// (VA2). A column of the same name is the user's, and stays hidden.
    #[test]
    fn a_ported_function_stays_only_as_a_call() {
        let t = pg("SELECT initcap(initcap) FROM t");
        assert!(t.payload.starts_with("SELECT initcap("), "{}", t.payload);
        assert_eq!(t.payload.matches("initcap").count(), 1, "{}", t.payload);
    }

    /// `ROLLUP (a)` stays on SQLite, whose grammar reads it as a call, so the server can report it
    /// there (VA3).
    #[test]
    fn rollup_stays_where_the_grammar_reads_a_call() {
        let t = tokenize("SELECT a FROM t GROUP BY ROLLUP (a)", None, Dialect::Sqlite).unwrap();
        assert!(t.payload.contains("ROLLUP ("), "{}", t.payload);
    }

    /// A built-in type name the parser reads as a custom name is public vocabulary and stays, so the
    /// server can read the column type (CT1b). A type the user declared is theirs and is hidden.
    #[test]
    fn built_in_type_names_stay_and_declared_ones_do_not() {
        let schema = |s: &str, d| {
            tokenize("SELECT 1", Some(s), d)
                .unwrap()
                .schema_payload
                .unwrap()
        };
        let ms = schema(
            "CREATE TYPE secret_flag FROM bit;\n\
             CREATE TABLE t ([a] [nvarchar](50), b secret_flag, c [dbo].[secret_kind])",
            Dialect::Mssql,
        );
        assert!(ms.contains("[nvarchar](50)"), "{ms}");
        for leaked in ["secret_flag", "secret_kind", "dbo"] {
            assert!(!ms.contains(leaked), "leaked {leaked}: {ms}");
        }
        let pg = schema(
            "CREATE TABLE t (g geometry, v vector(3), m \"SecretType\", e mood)",
            Dialect::Postgres,
        );
        assert!(pg.contains("geometry") && pg.contains("vector(3)"), "{pg}");
        for leaked in ["SecretType", "mood"] {
            assert!(!pg.contains(leaked), "leaked {leaked}: {pg}");
        }
    }

    #[test]
    fn same_identifier_gets_one_consistent_token() {
        let t = pg("SELECT a, a, b");
        // a → vqt0 (twice), b → vqt1
        assert_eq!(t.payload, "SELECT vqt0, vqt0, vqt1", "{}", t.payload);
    }

    #[test]
    fn query_and_schema_share_tokens() {
        let t = tokenize(
            "SELECT email FROM users",
            Some("CREATE TABLE users (email text)"),
            Dialect::Postgres,
        )
        .unwrap();
        let schema = t.schema_payload.unwrap();
        // whatever token `users`/`email` got in the query, the schema reuses it
        assert!(
            !schema.contains("users") && !schema.contains("email"),
            "{schema}"
        );
        assert!(schema.contains("vqt"), "{schema}");
        // users → vqt1 in the query ("SELECT vqt0 FROM vqt1"); schema's table is the same
        assert_eq!(t.payload, "SELECT vqt0 FROM vqt1", "{}", t.payload);
        assert!(
            schema.contains("vqt1"),
            "schema lost the shared table token: {schema}"
        );
    }

    /// The keyword functions reach the server as written, so it reads a function rather than a
    /// column (UR1, B), in a query and in a schema `DEFAULT`. A procedure called the same way and a
    /// quoted column named like a keyword stay hidden.
    #[test]
    fn keyword_functions_stay_and_lookalikes_do_not() {
        let q = pg("SELECT id FROM t WHERE d < CURRENT_DATE AND u = current_user").payload;
        assert!(
            q.contains("CURRENT_DATE") && q.contains("current_user"),
            "{q}"
        );
        let t = tokenize(
            "SELECT id FROM t",
            Some("CREATE TABLE t (id int, at timestamp DEFAULT CURRENT_TIMESTAMP)"),
            Dialect::Postgres,
        )
        .unwrap();
        let schema = t.schema_payload.unwrap();
        assert!(schema.contains("DEFAULT CURRENT_TIMESTAMP"), "{schema}");
        assert!(!pg("CALL my_proc").payload.contains("my_proc"));
        assert!(!pg(r#"SELECT "user" FROM t"#).payload.contains("user"));
    }

    /// An engine function name is kept where it is called and hidden where it names a column (D1).
    #[test]
    fn engine_function_names_stay_only_when_called() {
        let p = pg("SELECT stddev(total), bool_or(ok), variance FROM t").payload;
        assert!(p.contains("stddev(") && p.contains("bool_or("), "{p}");
        assert!(!p.contains("variance"), "{p}");
        assert!(!pg("SELECT stddev FROM t").payload.contains("stddev"));
    }

    /// The names the equivalence prover reads are kept the same way (UR19e step 1).
    #[test]
    fn prover_function_names_stay_only_when_called() {
        for f in [
            "grouping",
            "lpad",
            "rpad",
            "repeat",
            "strftime",
            "cume_dist",
            "percent_rank",
            "nth_value",
        ] {
            let called = pg(&format!("SELECT {f}(a, b) FROM t")).payload;
            assert!(called.contains(&format!("{f}(")), "{called}");
            assert!(
                !pg(&format!("SELECT {f} FROM t")).payload.contains(f),
                "{f}"
            );
        }
    }

    /// A MySQL schema with values the walk does not reach is tokenized, not refused (UR1, E), and
    /// none of those values reach the server.
    #[test]
    fn unwalked_strings_become_sentinels() {
        let schema = "CREATE TABLE t (id int PRIMARY KEY, kind enum('gold','lead'), \
                      tags set('red','blue'), note int COMMENT 'margin call') COMMENT='quarterly'";
        let t = tokenize("SELECT id FROM t", Some(schema), Dialect::Mysql).unwrap();
        let payload = t.schema_payload.unwrap();
        for value in ["gold", "lead", "red", "blue", "margin", "quarterly"] {
            assert!(!payload.contains(value), "{value} leaked: {payload}");
        }
        assert!(payload.contains("enum('vqs"), "{payload}");
    }

    /// In `check` an interval keeps its units and hides its numbers, so the engine reads an interval
    /// (UR1, D4). A unit the engine does not know, and every interval in `diff` (UR19), stay hidden.
    #[test]
    fn intervals_keep_units_in_check_only() {
        let t = pg("SELECT id FROM t WHERE at > now() - interval '30 days' AND n = 7");
        assert!(
            t.payload.contains(" days'") && !t.payload.contains("30"),
            "{}",
            t.payload
        );
        let restored: Vec<&String> = t.map.replacements().values().collect();
        assert!(restored.iter().any(|v| *v == "30"), "{restored:?}");
        let q = pg("SELECT id FROM t WHERE at > now() - interval '3 fortnights'").payload;
        assert!(q.contains("'vqs") && !q.contains("fortnights"), "{q}");
        let p = tokenize_pair(
            "SELECT id FROM t WHERE at > now() - interval '30 days'",
            "SELECT id FROM t WHERE at > now() - interval '7 days'",
            None,
            Dialect::Postgres,
        )
        .unwrap();
        assert!(
            !p.payload_a.contains("days") && p.payload_a.contains("'vqs"),
            "{}",
            p.payload_a
        );
    }

    #[test]
    fn quoted_identifiers_tokenize_and_case_folds() {
        // Unquoted Email and email, and quoted "email", are one name to the engine: one token, in
        // another case for the other spelling. Quoted "Email" is a different name. Quotes stay, so
        // a fix the server writes keeps a quoted name quoted (UR1, step 2).
        let t = pg(r#"SELECT Email, email, "Email", "email" FROM t"#);
        assert_eq!(t.payload, r#"SELECT Vqt0, vqt0, "vqt1", "vqt0" FROM vqt2"#);
        let restored = |token: &str| t.map.replacements()[token].clone();
        assert_eq!(restored("Vqt0"), "Email");
        assert_eq!(restored("vqt0"), "email");
        assert_eq!(restored("vqt1"), "Email");
    }

    #[test]
    fn string_sentinels_preserve_only_wildcard_shape() {
        // value-free (no `foo`), distinctive (`vqs`), wildcard shape preserved
        let p = pg("SELECT * FROM t WHERE c LIKE '%foo'").payload;
        assert!(p.contains("'%vqs") && !p.contains("foo"), "{p}");
        assert!(pg("SELECT * FROM t WHERE c LIKE 'foo%'")
            .payload
            .contains("vqs0%'"));
        assert!(pg("SELECT * FROM t WHERE c LIKE '%foo%'")
            .payload
            .contains("'%vqs0%'"));
        let plain = pg("SELECT * FROM t WHERE c = 'foo'").payload;
        assert!(plain.contains("'vqs") && !plain.contains('%'), "{plain}");
        assert!(pg("SELECT x FROM t WHERE y = 1.5").payload.contains(".0"));
    }

    #[test]
    fn literals_are_distinct_per_occurrence_and_restore() {
        // value-equality is hidden: two `5`s get *different* sentinels...
        let t = pg("SELECT * FROM t WHERE a = 5 OR a = 5");
        let sentinels: Vec<_> = t
            .payload
            .split_whitespace()
            .filter(|w| w.parse::<u64>().is_ok())
            .collect();
        assert_eq!(sentinels.len(), 2);
        assert_ne!(
            sentinels[0], sentinels[1],
            "value-equality leaked: {}",
            t.payload
        );
        assert!(!t.payload.contains(" 5"), "value leaked: {}", t.payload);

        // ...but detok restores the real values (a fix the server built over tokens)
        let fix = format!(r#"{{"fix":"a IN ({}, {})"}}"#, sentinels[0], sentinels[1]);
        let out = detokenize(&fix, &t.map).unwrap();
        assert!(out.contains("a IN (5, 5)"), "{out}");
    }

    #[test]
    fn detok_restores_values_in_fix_and_edits() {
        let t = pg("SELECT * FROM o WHERE x = 100 OR x = 250");
        let s: Vec<String> = t
            .map
            .replacements()
            .keys()
            .filter(|k| k.parse::<u64>().is_ok())
            .cloned()
            .collect();
        assert_eq!(s.len(), 2, "two distinct integer sentinels");

        // a server fix + edit over tokens; detok restores both real values (order-independent)
        let env = format!(
            r#"{{"fix":"x IN ({}, {})","edits":[{{"range":{{"start":{{"line":1,"column":1}},"end":{{"line":1,"column":2}}}},"replacement":"IN ({}, {})"}}]}}"#,
            s[0], s[1], s[0], s[1]
        );
        let out = detokenize(&env, &t.map).unwrap();
        for v in ["100", "250"] {
            assert!(out.contains(v), "value {v} not restored: {out}");
        }
    }

    #[test]
    fn privacy_gate_no_identifier_or_value_leaks() {
        // The hard gate: distinctive sensitive names/values must never reach the payload. Includes
        // identifiers that are sqlparser keywords (`name`, `value`, `token`) — the lexer leaked
        // those — and a leading-wildcard value whose shape we keep but whose text we don't.
        let cases = [
            "SELECT ssn, salary FROM employees WHERE name = 'topsecret'",
            "SELECT secret_col FROM private_table WHERE token = 'abc123xyz'",
            r#"SELECT "MixedCase" FROM "Schema"."Tbl" WHERE value = 42424242"#,
            "SELECT * FROM patients WHERE diagnosis LIKE '%cancer%'",
        ];
        let sensitive = [
            "ssn",
            "salary",
            "employees",
            "topsecret",
            "secret_col",
            "private_table",
            "abc123xyz",
            "MixedCase",
            "Schema",
            "Tbl",
            "patients",
            "diagnosis",
            "cancer",
            "42424242",
        ];
        for sql in cases {
            let t = pg(sql);
            for s in sensitive {
                assert!(
                    !t.payload.contains(s),
                    "leaked `{s}` in payload `{}`",
                    t.payload
                );
                assert!(
                    t.schema_payload.as_deref().is_none_or(|p| !p.contains(s)),
                    "leaked `{s}` in schema payload"
                );
            }
        }
    }

    #[test]
    fn detokenize_restores_names_in_text() {
        let t = pg("SELECT secret FROM t");
        let out = detokenize(r#"{"message":"column vqt0 is unknown"}"#, &t.map).unwrap();
        assert!(out.contains("column secret is unknown"), "{out}");
    }

    #[test]
    fn detokenize_remaps_span_to_original() {
        // "SELECT email FROM t" → "SELECT vqt0 FROM vqt1"; email is cols 8..13, vqt0 cols 8..12
        let t = pg("SELECT email FROM t");
        assert_eq!(t.payload, "SELECT vqt0 FROM vqt1");
        let env = r#"{"span":{"start":{"line":1,"column":8},"end":{"line":1,"column":12}}}"#;
        let out = detokenize(env, &t.map).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["span"]["start"]["column"], 8);
        assert_eq!(
            v["span"]["end"]["column"], 13,
            "email ends at col 13: {out}"
        );
    }
    /// What `Lines` replaced: walk the characters from the line start. The ASCII fast path is only
    /// worth having if it is indistinguishable from this, including on the lines it must refuse.
    fn walk_byte_at(s: &str, starts: &[usize], line: u64, column: u64) -> usize {
        let i = (line.max(1) as usize - 1).min(starts.len() - 1);
        let base = starts[i];
        s[base..]
            .char_indices()
            .nth(column.max(1) as usize - 1)
            .map_or(s.len(), |(j, _)| base + j)
    }

    #[test]
    fn ascii_fast_path_agrees_with_the_character_walk() {
        // Mixed deliberately: an ASCII line (fast path), a line with multi-byte characters (must
        // fall back), an empty line, and a last line with no trailing newline.
        let s = "SELECT a, b FROM t\nWHERE name = 'caf\u{e9} \u{2615}' AND x = 1\n\nORDER BY a";
        let starts: Vec<usize> = std::iter::once(0)
            .chain(
                s.bytes()
                    .enumerate()
                    .filter(|(_, b)| *b == b'\n')
                    .map(|(i, _)| i + 1),
            )
            .collect();
        let lines = Lines::of(s);
        for line in 1..=starts.len() as u64 + 1 {
            for column in 1..=60u64 {
                assert_eq!(
                    lines.byte_at(s, line, column),
                    walk_byte_at(s, &starts, line, column),
                    "byte_at disagreed at line {line}, column {column}"
                );
            }
        }
        for (byte, _) in s.char_indices() {
            let (l, c) = lines.loc_at(s, byte);
            assert_eq!(lines.byte_at(s, l, c), byte, "round-trip failed at {byte}");
        }
    }

    #[test]
    fn multibyte_names_still_tokenize_and_detokenize() {
        // The fast path must not fire on these lines: a multi-byte character means a column is no
        // longer a byte offset.
        let t = pg("SELECT \"caf\u{e9}\" FROM \"tabl\u{e9}\" WHERE x = 'na\u{ef}ve'");
        assert!(
            !t.payload.contains("caf\u{e9}"),
            "leaked a name: {}",
            t.payload
        );
        assert!(
            !t.payload.contains("na\u{ef}ve"),
            "leaked a literal: {}",
            t.payload
        );
        let out = detokenize(r#"{"message":"column vqt0 is unknown"}"#, &t.map).unwrap();
        assert!(out.contains("caf\u{e9}"), "{out}");
    }
    /// SH20: a named placeholder's name is private; one token per name, sigil kept, and it comes
    /// back named. Positions are structure and stay.
    #[test]
    fn named_placeholders_are_tokenized_and_positions_kept() {
        let cases = [
            (
                Dialect::Postgres,
                "SELECT id FROM users WHERE email = :customer_email OR alt = :customer_email",
                ':',
            ),
            (
                Dialect::Sqlite,
                "SELECT id FROM users WHERE email = @customer_email OR alt = @customer_email",
                '@',
            ),
            (
                Dialect::Sqlite,
                "SELECT id FROM users WHERE email = $customer_email OR alt = $customer_email",
                '$',
            ),
        ];
        for (dialect, sql, sigil) in cases {
            let t = tokenize(sql, None, dialect).unwrap();
            assert!(
                !t.payload.contains("customer_email"),
                "leaked: {}",
                t.payload
            );
            let marks: Vec<&str> = t
                .payload
                .match_indices(sigil)
                .map(|(i, _)| &t.payload[i..i + 5])
                .collect();
            assert_eq!(marks.len(), 2, "{}", t.payload);
            assert_eq!(marks[0], marks[1], "one token per name: {}", t.payload);
            let msg = format!(r#"{{"message":"parameter {} has no type"}}"#, marks[0]);
            let out = detokenize(&msg, &t.map).unwrap();
            assert!(out.contains(&format!("{sigil}customer_email")), "{out}");
        }
        for (dialect, sql, kept) in [
            (
                Dialect::Postgres,
                "SELECT id FROM users WHERE email = $1",
                "$1",
            ),
            (
                Dialect::Mysql,
                "SELECT id FROM users WHERE email = ?",
                "= ?",
            ),
            (
                Dialect::Sqlite,
                "SELECT id FROM users WHERE email = ?2",
                "?2",
            ),
        ] {
            let t = tokenize(sql, None, dialect).unwrap();
            assert!(t.payload.contains(kept), "{dialect:?}: {}", t.payload);
        }
    }
}
