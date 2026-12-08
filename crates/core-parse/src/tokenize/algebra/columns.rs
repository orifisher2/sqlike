//! Which columns the integer rewrites may trust (`super::canonical`).

use std::collections::HashSet;

use serde_json::Value;

use crate::model::ty::Type;
use crate::schema::Schema;

/// The column names an integer rewrite may trust: integer in every schema table the statements read
/// that has them, when no CTE or derived table in either could stand in for one, and not a
/// select-list alias in either.
pub(super) fn integer_columns(stmts: &[&Value], schema: &Schema) -> HashSet<String> {
    let mut read = HashSet::new();
    let mut aliases = HashSet::new();
    let mut opaque = false;
    for stmt in stmts {
        scan(stmt, &mut read, &mut aliases, &mut opaque);
    }
    if opaque {
        return HashSet::new();
    }
    let tables: Vec<_> = schema
        .tables()
        .into_iter()
        .filter(|(name, _)| read.contains(&name.to_lowercase()))
        .map(|(_, t)| t)
        .collect();
    let mut ints = HashSet::new();
    let mut other = HashSet::new();
    for t in tables {
        for c in &t.columns {
            let name = c.name.normalized();
            if c.ty == Type::Integer {
                ints.insert(name);
            } else {
                other.insert(name);
            }
        }
    }
    ints.retain(|c| !other.contains(c) && !aliases.contains(c));
    ints
}

fn scan(v: &Value, read: &mut HashSet<String>, aliases: &mut HashSet<String>, opaque: &mut bool) {
    match v {
        Value::Object(o) => {
            if o.contains_key("Derived") || o.get("with").is_some_and(|w| !w.is_null()) {
                *opaque = true;
            }
            if let Some(Value::Object(t)) = o.get("Table") {
                if let Some(last) = t
                    .get("name")
                    .and_then(Value::as_array)
                    .and_then(|n| n.last())
                {
                    if let Some(name) = last.pointer("/Identifier/value").and_then(Value::as_str) {
                        read.insert(name.to_lowercase());
                    }
                }
            }
            if let Some(alias) = o
                .get("ExprWithAlias")
                .and_then(|a| a.pointer("/alias/value"))
                .and_then(Value::as_str)
            {
                aliases.insert(alias.to_lowercase());
            }
            o.values().for_each(|x| scan(x, read, aliases, opaque));
        }
        Value::Array(a) => a.iter().for_each(|x| scan(x, read, aliases, opaque)),
        _ => {}
    }
}
