//! What the client can decide about a `diff` pair from values it can see, done before they are
//! hidden (UR19d, `docs/phase-ur19d-client-folding.md`). The server reads a hidden value by
//! identity only, so a rewrite that needs the value has to happen here.
//!
//! Each rewrite keeps the query's result exactly, edits the user's text in place, and leaves
//! anything it does not recognise as written. Postgres only until another dialect is measured (D3).

mod arith;
mod conjuncts;
mod joins;
mod pins;
mod rows;
mod scope;

use serde_json::Value;

use crate::Dialect;

/// `sql` with what the client can decide from its own values folded in, or `sql` unchanged.
pub(super) fn fold(sql: &str, schema: Option<&str>, dialect: Dialect) -> String {
    if dialect != Dialect::Postgres {
        return sql.to_string();
    }
    pins::fold(&rows::fold(sql, dialect), schema, dialect)
}

/// Every `SELECT` in the statement, a set operation's branches included.
fn each_select(v: &Value, f: &mut dyn FnMut(&Value)) {
    match v {
        Value::Object(o) => {
            if let Some(select) = o.get("Select") {
                f(select);
            }
            o.values().for_each(|x| each_select(x, f));
        }
        Value::Array(a) => a.iter().for_each(|x| each_select(x, f)),
        _ => {}
    }
}

/// `sql` with each `(start, end, text)` byte range replaced; the ranges do not overlap.
fn apply(sql: &str, mut edits: Vec<(usize, usize, String)>) -> String {
    let mut out = sql.to_string();
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    for (start, end, text) in edits {
        out.replace_range(start..end, &text);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::fold;
    use crate::Dialect;

    #[test]
    fn postgres_only() {
        let my = "SELECT a FROM (VALUES ROW(1), ROW(2)) AS t (a) LIMIT 5";
        assert_eq!(fold(my, None, Dialect::Mysql), my, "D3");
    }
}
