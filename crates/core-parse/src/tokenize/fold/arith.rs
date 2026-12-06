//! Integer arithmetic done on the client (UR19d step 3), over literals and over columns a `WHERE`
//! pins to one value, so `10 + 1`, and `DEPTNO + 1` under `DEPTNO = 10`, reach the server as the
//! constant 11 the other query of the pair already has.

use std::collections::HashMap;

use serde_json::Value;

use super::super::algebra::range;
use super::super::Lines;
use crate::parser::ast::Statement;
use crate::Dialect;

/// `sql` with the arithmetic done in every `SELECT`'s projection and `WHERE`, or unchanged. Not
/// in `GROUP BY`, `ORDER BY` or `DISTINCT ON`, where `1 + 1` is an expression and `2` a position.
/// `pinned` gives a column reference, by its start byte, the value a `WHERE` pins it to.
pub(super) fn fold(sql: &str, dialect: Dialect, pinned: &HashMap<usize, i32>) -> String {
    let Ok(stmts) = crate::parser::parse(sql, dialect) else {
        return sql.to_string();
    };
    let Ok([stmt]) = <[Statement; 1]>::try_from(stmts) else {
        return sql.to_string();
    };
    let Ok(json) = serde_json::to_value(&stmt) else {
        return sql.to_string();
    };
    let lines = Lines::of(sql);
    let mut edits = Vec::new();
    super::each_select(&json, &mut |select| {
        let items = select["projection"].as_array().into_iter().flatten();
        for item in items {
            let e = item
                .get("UnnamedExpr")
                .or_else(|| item.pointer("/ExprWithAlias/expr"));
            if let Some(e) = e {
                fold_constants(
                    e,
                    &Ctx {
                        sql,
                        lines: &lines,
                        pinned,
                    },
                    &mut edits,
                );
            }
        }
        fold_constants(
            &select["selection"],
            &Ctx {
                sql,
                lines: &lines,
                pinned,
            },
            &mut edits,
        );
    });
    super::apply(sql, edits)
}

struct Ctx<'a> {
    sql: &'a str,
    lines: &'a Lines,
    pinned: &'a HashMap<usize, i32>,
}

/// The outermost integer `+ - *` inside `e` whose value is known, each replaced by it.
fn fold_constants(e: &Value, cx: &Ctx, edits: &mut Vec<(usize, usize, String)>) {
    if e.get("BinaryOp").is_some() {
        if let Some(v) = int32(e, cx) {
            if let Some((start, end)) = range(cx.sql, cx.lines, e) {
                edits.push((start, end, v.to_string()));
            }
            return;
        }
    }
    // Not into a subquery or a window, which have their own clauses.
    if e.get("Subquery").is_some() || e.get("Exists").is_some() || e.get("InSubquery").is_some() {
        return;
    }
    match e {
        Value::Object(o) => o
            .iter()
            .filter(|(k, _)| *k != "over")
            .for_each(|(_, x)| fold_constants(x, cx, edits)),
        Value::Array(a) => a.iter().for_each(|x| fold_constants(x, cx, edits)),
        _ => {}
    }
}

/// An integer expression's value under Postgres `INTEGER` arithmetic, over literals and pinned
/// columns: `None` when any operand or step leaves 32 bits, which Postgres reports as an error.
fn int32(v: &Value, cx: &Ctx) -> Option<i32> {
    if let Some(n) = v.pointer("/Value/value/Number/0").and_then(Value::as_str) {
        return n.parse().ok();
    }
    if let Some(inner) = v.get("Nested") {
        return int32(inner, cx);
    }
    let ident = v
        .get("Identifier")
        .or_else(|| v.pointer("/CompoundIdentifier/0"));
    if let Some(span) = ident.and_then(|i| i.get("span")) {
        let start = cx.lines.byte_at(
            cx.sql,
            span.pointer("/start/line")?.as_u64()?,
            span.pointer("/start/column")?.as_u64()?,
        );
        return cx.pinned.get(&start).copied();
    }
    let b = v.get("BinaryOp")?;
    let (l, r) = (int32(b.get("left")?, cx)?, int32(b.get("right")?, cx)?);
    match b.get("op")?.as_str()? {
        "Plus" => l.checked_add(r),
        "Minus" => l.checked_sub(r),
        "Multiply" => l.checked_mul(r),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::fold;
    use crate::Dialect;

    #[test]
    fn literal_arithmetic_stays_inside_32_bits() {
        assert_eq!(
            fold(
                "SELECT 2 + 3 * 4 FROM emp",
                Dialect::Postgres,
                &Default::default()
            ),
            "SELECT 14 FROM emp"
        );
        assert_eq!(
            fold(
                "SELECT 2147483647 + 1 FROM emp",
                Dialect::Postgres,
                &Default::default()
            ),
            "SELECT 2147483647 + 1 FROM emp"
        );
    }
}
