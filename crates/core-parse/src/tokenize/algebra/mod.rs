//! The algebra a `diff` pair gets before its literals are hidden (UR19 step 4, the owner's D4).
//!
//! The server reads stand-ins by identity only: two queries that mean the same comparison prove
//! equal there only if they carry the same literal. So, on the real values and before tokenizing,
//! each comparison of a column with literals is rewritten into one form:
//!
//! - a literal moves across the comparison: `seats + 1 > 6` and `seats * 2 > 10` become
//!   `seats > 5`, flipping the comparison for a negative factor, and only when the division is
//!   exact;
//! - arithmetic between integer literals is done: `seats > 2 + 3` becomes `seats > 5`;
//! - a number is written one way: `5.0` and `05` become `5`;
//! - on an integer column, strict bounds become inclusive (`seats > 4` to `seats >= 5`) and
//!   `BETWEEN` becomes its two bounds, so `seats > 4 AND seats < 11` meets `BETWEEN 5 AND 10`.
//!
//! Exact or not at all: integers only, no division between literals, and the integer rewrites only
//! where every table the pair reads agrees the column is an integer and no CTE or derived table in
//! either query could stand in for one. Each rewrite edits the comparison's own text, so the rest of the
//! query reaches the tokenizer as the user wrote it. `check` does not use this: its findings point
//! at positions in the user's query.

use std::collections::HashSet;

use serde_json::Value;

use super::Lines;
use crate::dialect::Dialect;
use crate::schema::Schema;
use columns::integer_columns;
use terms::exact;
use terms::symbol;
pub(super) use terms::{column, eval, flipped, range};

mod columns;
mod terms;

/// Both queries of a pair with their comparisons in canonical form, or both unchanged when either
/// does not parse as one statement. The integer rewrites trust a column only where both queries
/// would: rewriting one query and not its partner leaves `SAL < 11` against `SAL <= 10`, which the
/// server cannot match (UR19e step 2).
pub(super) fn canonical(
    a: &str,
    b: &str,
    schema: Option<&str>,
    dialect: Dialect,
) -> (String, String) {
    let (Some(ja), Some(jb)) = (statement(a, dialect), statement(b, dialect)) else {
        return (a.to_string(), b.to_string());
    };
    let ints = schema
        .and_then(|ddl| Schema::from_ddl_with(ddl, dialect).ok())
        .map(|s| integer_columns(&[&ja, &jb], &s))
        .unwrap_or_default();
    (edit(a, &ja, &ints), edit(b, &jb, &ints))
}

pub(super) fn statement(sql: &str, dialect: Dialect) -> Option<Value> {
    let stmts = crate::parser::parse(sql, dialect).ok()?;
    let [stmt] = stmts.as_slice() else {
        return None;
    };
    serde_json::to_value(stmt).ok()
}

fn edit(sql: &str, json: &Value, ints: &HashSet<String>) -> String {
    let mut c = Canon {
        sql,
        lines: Lines::of(sql),
        ints,
        keys: HashSet::new(),
        edits: Vec::new(),
    };
    c.keys = whole_keys(json)
        .into_iter()
        .filter(|k| eval(k).is_some())
        .filter_map(|k| c.range(k))
        .collect();
    c.walk(json);
    let mut out = sql.to_string();
    c.edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    for (start, end, text) in c.edits {
        out.replace_range(start..end, &text);
    }
    out
}

struct Canon<'a> {
    sql: &'a str,
    lines: Lines,
    ints: &'a HashSet<String>,
    /// Where a whole `ORDER BY`, `GROUP BY` or `DISTINCT ON` key is literal arithmetic. Folded,
    /// `1 + 1` would reach the server as `2`, a column position (PO1).
    keys: HashSet<(usize, usize)>,
    edits: Vec<(usize, usize, String)>,
}

/// Every whole sort, grouping and `DISTINCT ON` key of `v`, at any depth.
fn whole_keys(v: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    let mut stack = vec![v];
    while let Some(v) = stack.pop() {
        match v {
            Value::Object(o) => {
                if o.contains_key("options") {
                    out.extend(o.get("expr"));
                }
                let grouped = o.get("group_by").and_then(|g| g.pointer("/Expressions/0"));
                let distinct = o.get("distinct").and_then(|d| d.get("On"));
                for list in [grouped, distinct].into_iter().flatten() {
                    out.extend(list.as_array().into_iter().flatten());
                }
                stack.extend(o.values());
            }
            Value::Array(a) => stack.extend(a),
            _ => {}
        }
    }
    out
}

impl Canon<'_> {
    fn walk(&mut self, v: &Value) {
        match v {
            Value::Object(o) => {
                if let Some(b) = o.get("BinaryOp") {
                    if self.comparison(b) || self.fold(v) {
                        return;
                    }
                }
                if let Some(b) = o.get("Between") {
                    if self.between(b) {
                        return;
                    }
                }
                if self.spelling(v) {
                    return;
                }
                o.values().for_each(|x| self.walk(x));
            }
            Value::Array(a) => a.iter().for_each(|x| self.walk(x)),
            _ => {}
        }
    }

    /// `column op literal`, after moving every literal across, in its canonical spelling.
    fn comparison(&mut self, b: &Value) -> bool {
        let Some(op) = b.get("op").and_then(Value::as_str) else {
            return false;
        };
        let (Some(left), Some(right)) = (b.get("left"), b.get("right")) else {
            return false;
        };
        let Some(_) = symbol(op) else {
            return false;
        };
        // The literal goes on the right.
        let (mut side, mut k, mut op) = match (exact(left), exact(right)) {
            (None, Some(k)) => (left, k, op),
            (Some(k), None) => (right, k, flipped(op).unwrap_or(op)),
            _ => return false,
        };
        // Move literals across until a column is left.
        for _ in 0..4 {
            if column(side).is_some() {
                break;
            }
            let inner = side.get("Nested").unwrap_or(side);
            let Some(ib) = inner.get("BinaryOp") else {
                return false;
            };
            let (Some(il), Some(ir), Some(iop)) = (
                ib.get("left"),
                ib.get("right"),
                ib.get("op").and_then(Value::as_str),
            ) else {
                return false;
            };
            let moved = match (iop, exact(il), exact(ir)) {
                ("Plus", None, Some(c)) => k.checked_sub(c).map(|k| (il, k, op)),
                ("Plus", Some(c), None) => k.checked_sub(c).map(|k| (ir, k, op)),
                ("Minus", None, Some(c)) => k.checked_add(c).map(|k| (il, k, op)),
                ("Minus", Some(c), None) => {
                    c.checked_sub(k).and_then(|k| Some((ir, k, flipped(op)?)))
                }
                ("Multiply", None, Some(c)) | ("Multiply", Some(c), None)
                    if c != 0 && k % c == 0 =>
                {
                    let x = if exact(il).is_none() { il } else { ir };
                    let op = if c < 0 { flipped(op) } else { Some(op) };
                    op.map(|op| (x, k / c, op))
                }
                _ => None,
            };
            let Some((x, nk, nop)) = moved else {
                return false;
            };
            (side, k, op) = (x, nk, nop);
        }
        let Some(name) = column(side) else {
            return false;
        };
        if self.ints.contains(&name) {
            (k, op) = match op {
                "Gt" => match k.checked_add(1) {
                    Some(k) => (k, "GtEq"),
                    None => return false,
                },
                "Lt" => match k.checked_sub(1) {
                    Some(k) => (k, "LtEq"),
                    None => return false,
                },
                other => (k, other),
            };
        }
        let Some(col) = self.text_of(side) else {
            return false;
        };
        let text = format!("{col} {} {k}", symbol(op).expect("a comparison"));
        self.replace(&Value::Array(vec![left.clone(), right.clone()]), text)
    }

    /// `x BETWEEN a AND b` on an integer column, as its two inclusive bounds.
    fn between(&mut self, b: &Value) -> bool {
        if b.get("negated").and_then(Value::as_bool) != Some(false) {
            return false;
        }
        let (Some(expr), Some(low), Some(high)) = (b.get("expr"), b.get("low"), b.get("high"))
        else {
            return false;
        };
        let (Some(name), Some(lo), Some(hi)) = (column(expr), eval(low), eval(high)) else {
            return false;
        };
        if !self.ints.contains(&name) {
            return false;
        }
        let Some(col) = self.text_of(expr) else {
            return false;
        };
        let text = format!("({col} >= {lo} AND {col} <= {hi})");
        self.replace(&Value::Array(vec![expr.clone(), high.clone()]), text)
    }

    /// Every integer literal written one way, wherever it stands (`05` is `5`), so two different
    /// integer stand-ins are two different values; the server may then rely on it (UR19,
    /// `canonical_numbers`).
    fn spelling(&mut self, v: &Value) -> bool {
        let Some(n) = v.pointer("/Value/value/Number/0").and_then(Value::as_str) else {
            return false;
        };
        if !n.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        let canonical = n.trim_start_matches('0');
        let canonical = if canonical.is_empty() { "0" } else { canonical };
        canonical == n || self.replace(v, canonical.to_string())
    }

    /// Integer arithmetic between literals alone, done.
    fn fold(&mut self, v: &Value) -> bool {
        let Some(n) = eval(v) else {
            return false;
        };
        if v.pointer("/Value").is_some() || self.range(v).is_some_and(|r| self.keys.contains(&r)) {
            return false;
        }
        self.replace(v, n.to_string())
    }

    /// The source text the leaves of `v` cover.
    fn text_of(&self, v: &Value) -> Option<String> {
        let (s, e) = self.range(v)?;
        Some(self.sql[s..e].to_string())
    }

    fn range(&self, v: &Value) -> Option<(usize, usize)> {
        range(self.sql, &self.lines, v)
    }

    fn replace(&mut self, v: &Value, text: String) -> bool {
        let Some((start, end)) = self.range(v) else {
            return false;
        };
        if self.sql[start..end] == text {
            return true;
        }
        self.edits.push((start, end, text));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEMA: &str = "CREATE TABLE s (id int PRIMARY KEY, seats int NOT NULL, price numeric)";

    fn canon(sql: &str) -> String {
        canonical(sql, sql, Some(SCHEMA), Dialect::Postgres).0
    }

    fn pair(a: &str, b: &str, schema: &str) -> (String, String) {
        canonical(a, b, Some(schema), Dialect::Postgres)
    }

    /// One query of a pair is not rewritten unless its partner can be too (UR19e step 2).
    #[test]
    fn the_integer_rewrites_take_both_queries_or_neither() {
        let top = "SELECT id FROM s WHERE seats < 11";
        let derived = "SELECT id FROM (SELECT id, seats FROM s) AS t WHERE seats < 11";
        assert_eq!(pair(top, derived, SCHEMA), (top.into(), derived.into()));
        let other = "CREATE TABLE s (id int PRIMARY KEY, seats int NOT NULL, price numeric); \
                     CREATE TABLE r (id int PRIMARY KEY, seats text)";
        let joined = "SELECT s.id FROM s JOIN r ON s.id = r.id WHERE s.seats < 11";
        assert_eq!(pair(top, joined, other), (top.into(), joined.into()));
        let (a, _) = pair(top, top, SCHEMA);
        assert_eq!(a, "SELECT id FROM s WHERE seats <= 10");
    }

    #[test]
    fn literals_move_across_and_fold() {
        assert_eq!(
            canon("SELECT id FROM s WHERE seats * 2 > 10"),
            "SELECT id FROM s WHERE seats >= 6"
        );
        assert_eq!(
            canon("SELECT id FROM s WHERE seats + 1 > 6"),
            "SELECT id FROM s WHERE seats >= 6"
        );
        assert_eq!(
            canon("SELECT id FROM s WHERE seats > 2 + 3"),
            "SELECT id FROM s WHERE seats >= 6"
        );
        assert_eq!(
            canon("SELECT id FROM s WHERE 10 < (seats * 2)"),
            "SELECT id FROM s WHERE seats >= 6"
        );
        assert_eq!(
            canon("SELECT id FROM s WHERE price * -2 >= 10"),
            "SELECT id FROM s WHERE price <= -5"
        );
    }

    #[test]
    fn integer_bounds_meet() {
        let a = canon("SELECT id FROM s WHERE seats > 4 AND seats < 11");
        let b = canon("SELECT id FROM s WHERE seats BETWEEN 5 AND 10");
        assert_eq!(a, "SELECT id FROM s WHERE seats >= 5 AND seats <= 10");
        assert_eq!(b, "SELECT id FROM s WHERE (seats >= 5 AND seats <= 10)");
        assert_eq!(
            canon("SELECT id FROM s WHERE seats > 5.0"),
            canon("SELECT id FROM s WHERE seats > 5")
        );
    }

    /// A whole key that is literal arithmetic stays as written: folded, `1 + 1` would be read as
    /// the second column (PO1). Inside a larger key, and everywhere else, it still folds.
    #[test]
    fn a_constant_key_is_not_folded_into_a_position() {
        for sql in [
            "SELECT id, seats FROM s ORDER BY 1 + 1",
            "SELECT id, seats FROM s ORDER BY (1 + 1) DESC",
            "SELECT COUNT(*) FROM s GROUP BY 0 + 1",
            "SELECT DISTINCT ON (1 + 1) id, seats FROM s",
            "SELECT id, seats FROM s ORDER BY +2",
        ] {
            assert_eq!(canon(sql), sql);
        }
        assert_eq!(
            canon("SELECT id FROM s GROUP BY id, 2 + 3 ORDER BY seats + (1 + 1)"),
            "SELECT id FROM s GROUP BY id, 2 + 3 ORDER BY seats + (2)"
        );
        assert_eq!(
            canon("SELECT id FROM s ORDER BY 01"),
            "SELECT id FROM s ORDER BY 1"
        );
    }

    /// An exact division between literals in a comparison is its quotient (UR19e step 3, the
    /// shape of Calcite pair 9). Not exact, by zero, or outside a comparison: left as written.
    #[test]
    fn exact_division_in_a_comparison() {
        assert_eq!(
            canon("SELECT id FROM s WHERE seats + 10 / 2 = 13"),
            canon("SELECT id FROM s WHERE seats + 5 = 13")
        );
        assert_eq!(
            canon("SELECT id FROM s WHERE seats > 10 / 2"),
            "SELECT id FROM s WHERE seats >= 6"
        );
        assert_eq!(
            canon("SELECT id FROM s WHERE seats * 2 = -12 / 3"),
            "SELECT id FROM s WHERE seats = -2"
        );
        for sql in [
            "SELECT id FROM s WHERE seats > 7 / 2",
            "SELECT id FROM s WHERE seats + 10 / 0 = 13",
            "SELECT id FROM s WHERE seats > 0 / 0",
            "SELECT 10 / 2 FROM s",
        ] {
            assert_eq!(canon(sql), sql);
        }
    }

    /// Not exact, not an integer, not known: left as written.
    #[test]
    fn what_is_left_alone() {
        for sql in [
            "SELECT id FROM s WHERE seats * 2 > 11",
            "SELECT id FROM s WHERE price > 4.5",
            "SELECT id FROM s WHERE seats / 2 > 5",
            "WITH c AS (SELECT seats FROM s) SELECT seats FROM c WHERE seats < 11",
            "SELECT id FROM s WHERE seats * 0 > 0",
        ] {
            assert_eq!(canon(sql), sql);
        }
        // An integer is written one way everywhere, not only in a comparison.
        assert_eq!(
            canon("SELECT * FROM (VALUES (05), (5), (007)) AS v (x)"),
            "SELECT * FROM (VALUES (5), (5), (7)) AS v (x)"
        );
        // A non-integer column keeps its strict bound.
        assert_eq!(
            canon("SELECT id FROM s WHERE price > 4"),
            "SELECT id FROM s WHERE price > 4"
        );
    }
}
