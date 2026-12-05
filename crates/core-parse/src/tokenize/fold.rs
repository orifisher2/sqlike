//! What the client can decide about a `diff` pair from values it can see, done before they are
//! hidden (UR19d, `docs/phase-ur19d-client-folding.md`). The server reads a hidden value by
//! identity only, so a rewrite that needs the value has to happen here.
//!
//! Each rewrite keeps the query's result exactly, edits the user's text in place, and leaves
//! anything it does not recognise as written. Postgres only until another dialect is measured (D3).

use serde_json::Value;

use super::Lines;
use crate::Dialect;

/// `sql` with what the client can decide from its own values folded in, or `sql` unchanged.
pub(super) fn fold(sql: &str, dialect: Dialect) -> String {
    if dialect != Dialect::Postgres {
        return sql.to_string();
    }
    let Ok(stmts) = crate::parser::parse(sql, dialect) else {
        return sql.to_string();
    };
    let [stmt] = stmts.as_slice() else {
        return sql.to_string();
    };
    let Ok(json) = serde_json::to_value(stmt) else {
        return sql.to_string();
    };
    let lines = Lines::of(sql);
    let mut edits = Vec::new();
    each_query(&json, &mut |q| {
        if let Some(edit) = unneeded_row_limit(q, sql, &lines) {
            edits.push(edit);
        }
    });
    let mut out = sql.to_string();
    edits.sort_by_key(|e: &(usize, usize)| std::cmp::Reverse(e.0));
    for (start, end) in edits {
        out.replace_range(start..end, "");
    }
    out
}

/// Every `Query` object in the statement, outermost first.
fn each_query(v: &Value, f: &mut dyn FnMut(&Value)) {
    match v {
        Value::Object(o) => {
            if o.contains_key("body") && o.contains_key("fetch") {
                f(v);
            }
            o.values().for_each(|x| each_query(x, f));
        }
        Value::Array(a) => a.iter().for_each(|x| each_query(x, f)),
        _ => {}
    }
}

/// Step 1: a `LIMIT n` or `FETCH FIRST n ROWS ONLY` over nothing but literal `VALUES` rows,
/// with `n` no smaller than their number, cannot cut a row; the byte range of the clause to
/// delete, with the space before it.
fn unneeded_row_limit(q: &Value, sql: &str, lines: &Lines) -> Option<(usize, usize)> {
    let count = literal_row_count(&q["body"])?;
    let (quantity, keyword) = match (&q["fetch"], &q["limit_clause"]) {
        (fetch, Value::Null) if !fetch.is_null() => {
            if fetch["with_ties"] != false || fetch["percent"] != false {
                return None;
            }
            (&fetch["quantity"]["Value"], "FETCH")
        }
        (Value::Null, limit) => {
            let lo = &limit["LimitOffset"];
            if !lo["offset"].is_null() || lo["limit_by"].as_array().is_some_and(|a| !a.is_empty()) {
                return None;
            }
            (&lo["limit"]["Value"], "LIMIT")
        }
        _ => return None,
    };
    let n = quantity["value"]["Number"][0].as_str()?;
    if !at_least(n, count) {
        return None;
    }
    let at = |p: &Value| {
        let (line, column) = (p["line"].as_u64()?, p["column"].as_u64()?);
        Some(lines.byte_at(sql, line, column))
    };
    let (start, end) = (
        at(&quantity["span"]["start"])?,
        at(&quantity["span"]["end"])?,
    );
    clause_around(sql, start, end, keyword)
}

/// The number of rows `body` returns when it is a `SELECT` of plain columns and literals over
/// literal `VALUES` rows only, with nothing that could add or drop a row.
fn literal_row_count(body: &Value) -> Option<usize> {
    let select = &body["Select"];
    let plain = select["selection"].is_null()
        && select["having"].is_null()
        && select["qualify"].is_null()
        && select["distinct"].is_null()
        && select["group_by"]["Expressions"][0]
            .as_array()
            .is_some_and(Vec::is_empty)
        && select["projection"].as_array()?.iter().all(plain_item);
    if !plain {
        return None;
    }
    let [from] = select["from"].as_array()?.as_slice() else {
        return None;
    };
    if from["joins"].as_array().is_some_and(|j| !j.is_empty()) {
        return None;
    }
    let sub = &from["relation"]["Derived"]["subquery"];
    let quiet = sub["with"].is_null()
        && sub["fetch"].is_null()
        && sub["limit_clause"].is_null()
        && sub["order_by"].is_null();
    let rows = sub["body"]["Values"]["rows"].as_array()?;
    (quiet
        && rows.iter().all(|r| {
            r["content"]
                .as_array()
                .is_some_and(|c| c.iter().all(is_literal))
        }))
    .then_some(rows.len())
}

/// A projection item that maps one row to one row: `*`, a column, a literal, or either aliased.
fn plain_item(item: &Value) -> bool {
    let e = match item {
        Value::Object(o) if o.contains_key("Wildcard") => return true,
        Value::Object(o) if o.contains_key("UnnamedExpr") => &item["UnnamedExpr"],
        Value::Object(o) if o.contains_key("ExprWithAlias") => &item["ExprWithAlias"]["expr"],
        _ => return false,
    };
    is_literal(e) || e.get("Identifier").is_some() || e.get("CompoundIdentifier").is_some()
}

fn is_literal(e: &Value) -> bool {
    e.get("Value").is_some()
}

/// Whether the decimal integer `n` is at least `count`, read exactly: a `FETCH` count may exceed
/// any 64-bit integer.
fn at_least(n: &str, count: usize) -> bool {
    let digits = n.trim_start_matches('0');
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return n.bytes().all(|b| b == b'0') && count == 0;
    }
    let c = count.to_string();
    (digits.len(), digits) >= (c.len(), c.as_str())
}

/// The bytes of the whole clause around the count at `start..end`, from the space before its
/// keyword to its last word, when the words around the count are exactly the clause's own
/// (`LIMIT n`, `FETCH FIRST|NEXT n ROW|ROWS ONLY`); `None` for anything else, such as a comment.
fn clause_around(sql: &str, start: usize, end: usize, keyword: &str) -> Option<(usize, usize)> {
    let before: Vec<&str> = sql[..start].split_whitespace().rev().take(2).collect();
    let after: Vec<&str> = sql[end..].split_whitespace().take(2).collect();
    let up = |w: &&str| w.to_ascii_uppercase();
    let (lead, tail) = match keyword {
        "LIMIT" if before.first().map(up).as_deref() == Some("LIMIT") => (1, 0),
        "FETCH"
            if before.len() == 2
                && up(&before[1]) == "FETCH"
                && matches!(up(&before[0]).as_str(), "FIRST" | "NEXT")
                && after.len() == 2
                && matches!(up(&after[0]).as_str(), "ROW" | "ROWS")
                && up(&after[1]) == "ONLY" =>
        {
            (2, 2)
        }
        _ => return None,
    };
    // Back over the lead words and the space before them; forward over the tail words.
    let mut from = start;
    for _ in 0..lead {
        from = sql[..from].trim_end().len();
        from = sql[..from].rfind(char::is_whitespace).map_or(0, |i| i + 1);
    }
    from = sql[..from].trim_end().len();
    let mut to = end;
    for _ in 0..tail {
        to += sql[to..].len() - sql[to..].trim_start().len();
        to += sql[to..]
            .find(char::is_whitespace)
            .unwrap_or(sql.len() - to);
    }
    Some((from, to))
}

#[cfg(test)]
mod tests {
    use super::fold;
    use crate::Dialect;

    fn pg(sql: &str) -> String {
        fold(sql, Dialect::Postgres)
    }

    #[test]
    fn a_fetch_that_cannot_cut_a_literal_row_goes() {
        assert_eq!(
            pg(
                "SELECT \"EXPR$0\" AS T1 FROM (VALUES (1), (2), (3)) AS t (\"EXPR$0\") \
                FETCH NEXT 9823372036854775807 ROWS ONLY"
            ),
            "SELECT \"EXPR$0\" AS T1 FROM (VALUES (1), (2), (3)) AS t (\"EXPR$0\")"
        );
        assert_eq!(
            pg("SELECT a FROM (VALUES (1), (2)) AS t (a) LIMIT 2"),
            "SELECT a FROM (VALUES (1), (2)) AS t (a)"
        );
        assert_eq!(
            pg("SELECT a FROM (VALUES (1), (2)) AS t (a) ORDER BY a FETCH FIRST 5 ROW ONLY"),
            "SELECT a FROM (VALUES (1), (2)) AS t (a) ORDER BY a"
        );
    }

    /// Anything that could cut, add or drop a row, or that is not the clause as expected, stays.
    #[test]
    fn everything_else_stays() {
        for sql in [
            "SELECT a FROM (VALUES (1), (2), (3)) AS t (a) LIMIT 2",
            "SELECT a FROM (VALUES (1), (2)) AS t (a) LIMIT 5 OFFSET 1",
            "SELECT a FROM (VALUES (1), (2)) AS t (a) WHERE a > 1 LIMIT 5",
            "SELECT DISTINCT a FROM (VALUES (1), (2)) AS t (a) LIMIT 5",
            "SELECT a FROM (VALUES (1), (2)) AS t (a), u LIMIT 5",
            "SELECT generate_series(1, a) FROM (VALUES (1), (2)) AS t (a) LIMIT 5",
            "SELECT a FROM t LIMIT 5",
            "SELECT a FROM (VALUES (1), (2)) AS t (a) FETCH FIRST 5 ROWS WITH TIES",
            "SELECT a FROM (VALUES (1), (2)) AS t (a) LIMIT /* keep */ 5",
        ] {
            assert_eq!(pg(sql), sql, "{sql}");
        }
        let my = "SELECT a FROM (VALUES ROW(1), ROW(2)) AS t (a) LIMIT 5";
        assert_eq!(fold(my, Dialect::Mysql), my, "Postgres only (D3)");
    }
}
