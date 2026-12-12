//! Reading literals, columns and source spans in the parse tree, for the algebra and `fold`.

use serde_json::Value;

use super::super::Lines;

/// An integer literal's value, through `Nested` and integer `+ - *`.
pub(in crate::tokenize) fn eval(v: &Value) -> Option<i64> {
    evaluate(v, false)
}

/// [`eval`], and also through a division that is exact (UR19e step 3). Only for a comparison's
/// operands: there only the value is read, and an exact quotient is the same value on every
/// engine, though `10 / 2` is the decimal `5.0000` on MySQL and `5.0` on DuckDB.
pub(super) fn exact(v: &Value) -> Option<i64> {
    evaluate(v, true)
}

fn evaluate(v: &Value, division: bool) -> Option<i64> {
    if let Some(n) = v.pointer("/Value/value/Number/0").and_then(Value::as_str) {
        return integral(n);
    }
    if let Some(inner) = v.get("Nested") {
        return evaluate(inner, division);
    }
    if let Some(u) = v.get("UnaryOp") {
        return match u.get("op")?.as_str()? {
            "Minus" => evaluate(u.get("expr")?, division)?.checked_neg(),
            "Plus" => evaluate(u.get("expr")?, division),
            _ => None,
        };
    }
    let b = v.get("BinaryOp")?;
    let (l, r) = (
        evaluate(b.get("left")?, division)?,
        evaluate(b.get("right")?, division)?,
    );
    match b.get("op")?.as_str()? {
        "Plus" => l.checked_add(r),
        "Minus" => l.checked_sub(r),
        "Multiply" => l.checked_mul(r),
        // `7 / 2` truncates on some engines and not others, and `1 / 0` is an error or NULL.
        "Divide" if division && r != 0 && l % r == 0 => l.checked_div(r),
        _ => None,
    }
}

/// `05`, `5.0` and `5.00` are the integer 5; `5.5` is not an integer.
fn integral(n: &str) -> Option<i64> {
    let (whole, frac) = n.split_once('.').unwrap_or((n, ""));
    if !frac.bytes().all(|b| b == b'0') || whole.is_empty() {
        return None;
    }
    whole.parse().ok()
}

pub(in crate::tokenize) fn flipped(op: &str) -> Option<&'static str> {
    Some(match op {
        "Gt" => "Lt",
        "GtEq" => "LtEq",
        "Lt" => "Gt",
        "LtEq" => "GtEq",
        "Eq" => "Eq",
        "NotEq" => "NotEq",
        _ => return None,
    })
}

pub(super) fn symbol(op: &str) -> Option<&'static str> {
    Some(match op {
        "Gt" => ">",
        "GtEq" => ">=",
        "Lt" => "<",
        "LtEq" => "<=",
        "Eq" => "=",
        "NotEq" => "<>",
        _ => return None,
    })
}

/// A bare column: `seats` or `t.seats`, with its name.
pub(in crate::tokenize) fn column(v: &Value) -> Option<String> {
    let ident = match v {
        Value::Object(o) if o.contains_key("Identifier") => o.get("Identifier")?,
        Value::Object(o) => o.get("CompoundIdentifier")?.as_array()?.last()?,
        _ => return None,
    };
    let name = ident.get("value")?.as_str()?;
    Some(match ident.get("quote_style") {
        Some(Value::Null) | None => name.to_lowercase(),
        Some(_) => name.to_string(),
    })
}

/// The byte range the leaves of `v` cover in `sql`, widened to keep parentheses balanced.
pub(in crate::tokenize) fn range(sql: &str, lines: &Lines, v: &Value) -> Option<(usize, usize)> {
    let mut spans = Vec::new();
    leaf_spans(v, &mut spans);
    let at = |p: &Value| -> Option<usize> {
        Some(lines.byte_at(sql, p.get("line")?.as_u64()?, p.get("column")?.as_u64()?))
    };
    let mut start = usize::MAX;
    let mut end = 0;
    for s in spans {
        start = start.min(at(s.get("start")?)?);
        end = end.max(at(s.get("end")?)?);
    }
    if start >= end {
        return None;
    }
    // A `Nested` operand's parentheses are not leaves: take in each one the range opens or
    // closes.
    loop {
        let t = &sql[start..end];
        let (open, close) = (t.matches('(').count(), t.matches(')').count());
        if close > open {
            start = sql[..start].rfind('(')?;
        } else if open > close {
            end += sql[end..].find(')')? + 1;
        } else {
            return Some((start, end));
        }
    }
}

fn leaf_spans<'v>(v: &'v Value, out: &mut Vec<&'v Value>) {
    match v {
        Value::Object(o) => {
            if let Some(span) = o.get("span") {
                out.push(span);
            }
            o.iter()
                .filter(|(k, _)| *k != "span")
                .for_each(|(_, x)| leaf_spans(x, out));
        }
        Value::Array(a) => a.iter().for_each(|x| leaf_spans(x, out)),
        _ => {}
    }
}
