//! The one query shape the search computes (D3).

use super::eval::{Eval, Val};
use super::Outcome;
use crate::model::stage::{Distinct, RelationRef};
use crate::model::{resolve_with, translate, Analyzed, Expr, From, Relation};
use crate::schema::Schema;
use crate::Dialect;

/// A query that is one filter and one projection over one base table (D3).
pub(super) struct Simple {
    pub table: String,
    filter: Vec<Expr>,
    pub outputs: Vec<(String, Expr)>,
}

impl Simple {
    pub(super) fn read(sql: &str, schema: &Schema, dialect: Dialect) -> Option<Simple> {
        let [statement] = &crate::parser::parse(sql, dialect).ok()?[..] else {
            return None;
        };
        let Analyzed::Query(query) = translate(statement) else {
            return None;
        };
        let query = resolve_with(query, Some(schema), dialect).ok()?;
        let query = query.query();
        let Relation::Stage(stage) = &query.body else {
            return None;
        };
        let Some(From::Relation(RelationRef::BaseTable {
            name,
            alias_columns,
            ..
        })) = &stage.from
        else {
            return None;
        };
        let plain = query.ctes.is_empty()
            && stage.ctes.is_empty()
            && alias_columns.is_empty()
            && stage.grouping.is_none()
            && stage.having.is_empty()
            && stage.qualify.is_empty()
            && stage.windows.is_empty()
            && matches!(stage.distinct, Distinct::No)
            && stage.ordering.is_empty()
            && stage.limit.is_none()
            && stage.offset.is_none();
        if !plain {
            return None;
        }
        let mut outputs = Vec::new();
        for item in &stage.projection {
            let name = match (&item.alias, &item.expr) {
                (Some(alias), _) => alias.normalized(),
                (None, Expr::Column(c)) => c.name.normalized(),
                // An unnamed expression's name is the engine's, and `rows` is read by name.
                _ => return None,
            };
            if outputs.iter().any(|(n, _)| *n == name) {
                return None;
            }
            outputs.push((name, item.expr.clone()));
        }
        outputs.sort_by(|x, y| x.0.cmp(&y.0));
        Some(Simple {
            table: name.key(),
            filter: stage.filter.clone(),
            outputs,
        })
    }

    pub(super) fn exprs(&self) -> impl Iterator<Item = &Expr> {
        self.filter.iter().chain(self.outputs.iter().map(|o| &o.1))
    }

    /// The query's result on the row, or `None` where a value cannot be computed.
    pub(super) fn run(&self, eval: &Eval) -> Option<Outcome> {
        for conjunct in &self.filter {
            match eval.value(conjunct)? {
                Val::Bool(true) => {}
                Val::Bool(false) => return Some(None),
                _ => return None,
            }
        }
        let values = self
            .outputs
            .iter()
            .map(|(name, e)| Some((name.clone(), eval.value(e)?.output()?)));
        Some(Some(values.collect::<Option<_>>()?))
    }
}
