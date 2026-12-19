//! UR19f (`docs/phase-ur19f-hidden-intervals.md`, step 2): whether the client vouches that every
//! interval it hides is one the engine reads. The length and any unit in the text are hidden; the
//! server is told one yes or no for the pair, and only then compares a hidden interval by identity.

use serde_json::Value;

use crate::dialect::Dialect;
use crate::parser::ast::{self, DateTimeField, Expr, Interval};

/// Yes when the pair hides at least one interval written as text and the raw path's own reader
/// reads every one, so a client never vouches for text the raw path leaves opaque. Only on Postgres
/// and DuckDB, the engines that read units inside the text; a lone sign (`'1 month - 1 day'`) only
/// on Postgres, which alone reads it.
pub(super) fn valid(sqls: [&str; 2], dialect: Dialect) -> bool {
    let signs = match dialect {
        Dialect::Postgres => true,
        Dialect::Duckdb => false,
        Dialect::Mysql | Dialect::Mariadb | Dialect::Sqlite | Dialect::Mssql => return false,
    };
    let mut found = Vec::new();
    for sql in sqls {
        let Some(stmt) = super::algebra::statement(sql, dialect) else {
            return false;
        };
        collect(&stmt, &mut found);
    }
    let texts: Vec<_> = found.into_iter().flatten().collect();
    !texts.is_empty()
        && texts.iter().all(|(iv, text)| {
            let signed = text.split_whitespace().any(|w| w == "-");
            crate::model::translate::interval_parts(iv).is_some() && (signs || !signed)
        })
}

/// Every `INTERVAL` written as text, with the text, read from the JSON form. `None` stands for one
/// the raw path cannot read (a precision, a range, a value that is not a string with a field it
/// knows), so the pair is not vouched for. Read field by field rather than deserialized whole:
/// deserializing an `Interval` brings the whole expression tree's decoder into the browser bundle.
fn collect(v: &Value, out: &mut Vec<Option<(Interval, String)>>) {
    match v {
        Value::Object(o) => {
            for (k, x) in o {
                if k == "Interval" {
                    if let Some(iv) = interval(x) {
                        out.push(iv);
                    }
                }
                collect(x, out);
            }
        }
        Value::Array(a) => a.iter().for_each(|x| collect(x, out)),
        _ => {}
    }
}

/// `None` when `x` is not an interval expression at all (the `INTERVAL` type of a cast), `Some(None)`
/// for one the client cannot vouch for, and the interval with its text otherwise.
fn interval(x: &Value) -> Option<Option<(Interval, String)>> {
    let o = x.as_object()?;
    let value = o.get("value")?;
    let plain = [
        "leading_precision",
        "last_field",
        "fractional_seconds_precision",
    ]
    .iter()
    .all(|f| o.get(*f).is_some_and(Value::is_null));
    let text = value
        .pointer("/Value/value/SingleQuotedString")
        .and_then(Value::as_str);
    let (Some(text), true) = (text, plain) else {
        return Some(None);
    };
    let leading_field = match o.get("leading_field") {
        Some(Value::Null) | None => None,
        Some(f) => match serde_json::from_value::<DateTimeField>(f.clone()) {
            Ok(f) => Some(f),
            Err(_) => return Some(None),
        },
    };
    let iv = Interval {
        value: Box::new(Expr::value(ast::Value::SingleQuotedString(
            text.to_string(),
        ))),
        leading_field,
        leading_precision: None,
        last_field: None,
        fractional_seconds_precision: None,
    };
    Some(Some((iv, text.to_string())))
}

#[cfg(test)]
mod tests {
    use crate::dialect::Dialect;
    use crate::tokenize::tokenize_pair;

    fn vouched(a: &str, dialect: Dialect) -> bool {
        tokenize_pair(a, "SELECT id FROM t", None, dialect)
            .unwrap()
            .valid_intervals
    }

    #[test]
    fn the_client_vouches_only_for_intervals_the_raw_path_reads() {
        let at = |iv: &str| format!("SELECT id FROM t WHERE b < now() - INTERVAL {iv}");
        for yes in ["'30 days'", "'1 week'", "'3' MONTH", "'2 hours 30 minutes'"] {
            assert!(vouched(&at(yes), Dialect::Postgres), "{yes}");
            assert!(vouched(&at(yes), Dialect::Duckdb), "{yes}");
        }
        assert!(vouched(&at("'1 month - 1 day'"), Dialect::Postgres));
        assert!(!vouched(&at("'1 month - 1 day'"), Dialect::Duckdb));
        for no in ["'1 fortnight'", "'1' WEEK", "'1 2' DAY TO HOUR", "'1'"] {
            assert!(!vouched(&at(no), Dialect::Postgres), "{no}");
        }
        // One unreadable interval withholds the word for the pair.
        let both = "SELECT id FROM t WHERE b < now() - INTERVAL '1 day' \
                    AND c < now() - INTERVAL '1 fortnight'";
        assert!(!vouched(both, Dialect::Postgres));
    }

    #[test]
    fn nothing_is_said_without_an_interval_in_text_or_off_postgres_and_duckdb() {
        assert!(!vouched(
            "SELECT id FROM t WHERE b < now()",
            Dialect::Postgres
        ));
        assert!(!vouched(
            "SELECT id FROM t WHERE b < '1 day'::interval",
            Dialect::Postgres
        ));
        let mysql = "SELECT id FROM t WHERE b < b - INTERVAL '30' DAY";
        assert!(!vouched(mysql, Dialect::Mysql));
        assert!(!vouched(mysql, Dialect::Mariadb));
    }
}
