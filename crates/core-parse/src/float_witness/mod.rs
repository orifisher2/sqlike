//! A row that separates two queries whose float arithmetic is grouped differently (FL2,
//! `docs/phase-fl2-float-witness.md`).
//!
//! The server cannot find one through a client: the row depends on the literals, and a client
//! hides them. So this runs wherever the user's own text is readable, on a fixed list of rows, and
//! only ever turns an undecided `rows` into a difference.

mod candidates;
mod eval;
mod simple;

use std::fmt;

use crate::equivalence::{Confidence, EquivalenceVerdict, FacetVerdict};
use crate::schema::Schema;
use crate::Dialect;
use candidates::Leaves;
use eval::Eval;
use simple::Simple;

/// One row of one table on which the two queries return different results.
#[derive(Debug, Clone, PartialEq)]
pub struct Witness {
    table: String,
    cells: Vec<(String, String)>,
    a: Outcome,
    b: Outcome,
}

impl Witness {
    /// The row: each column the pair reads and its value, as text an engine reads.
    pub fn cells(&self) -> &[(String, String)] {
        &self.cells
    }
}

/// What a query returns on the row: nothing, or one row of values by output name.
type Outcome = Option<Vec<(String, f64)>>;

impl fmt::Display for Witness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cells: Vec<String> = self.cells.iter().map(|(c, v)| format!("{c}={v}")).collect();
        let returns = |o: &Outcome| match o {
            None => "no row".to_string(),
            Some(values) => {
                let values: Vec<String> = values.iter().map(|(c, v)| format!("{c}={v}")).collect();
                format!("one row ({})", values.join(", "))
            }
        };
        write!(
            f,
            "counterexample database:\n  {} x1: {}\n  floating-point arithmetic rounds: the first \
             query returns {}, the second {}",
            self.table,
            cells.join(", "),
            returns(&self.a),
            returns(&self.b)
        )
    }
}

/// `verdict` with an undecided `rows` decided by a separating row, where one is found.
pub fn refine(
    verdict: EquivalenceVerdict,
    sql_a: &str,
    sql_b: &str,
    schema: Option<&str>,
    dialect: Dialect,
) -> EquivalenceVerdict {
    if verdict.reasons.is_some() || !matches!(verdict.facets.rows, FacetVerdict::Undecided { .. }) {
        return verdict;
    }
    let Some(witness) = schema.and_then(|s| find(sql_a, sql_b, s, dialect)) else {
        return verdict;
    };
    let mut facets = verdict.facets;
    facets.rows = FacetVerdict::Differ {
        detail: witness.to_string(),
        by: Confidence::Bounded,
        assuming: None,
        cases: Vec::new(),
    };
    EquivalenceVerdict::from_facets(facets)
}

/// [`refine`] on a verdict's JSON, for the web client, which holds it as text.
pub fn refine_json(
    verdict: &str,
    sql_a: &str,
    sql_b: &str,
    schema: Option<&str>,
    dialect: Dialect,
) -> Result<String, serde_json::Error> {
    Ok(refine(
        serde_json::from_str(verdict)?,
        sql_a,
        sql_b,
        schema,
        dialect,
    )
    .to_json())
}

/// The shortest row of the candidate list on which the two queries differ.
pub fn find(sql_a: &str, sql_b: &str, schema: &str, dialect: Dialect) -> Option<Witness> {
    let schema = Schema::from_ddl_with(schema, dialect).ok()?;
    let (a, b) = (
        Simple::read(sql_a, &schema, dialect)?,
        Simple::read(sql_b, &schema, dialect)?,
    );
    // `rows` is read by output name; two different sets of names are the `columns` facets' to
    // report.
    if a.table != b.table
        || !a
            .outputs
            .iter()
            .map(|o| &o.0)
            .eq(b.outputs.iter().map(|o| &o.0))
    {
        return None;
    }
    let table = schema.table_key(&a.table)?;
    let mut leaves = Leaves::default();
    for q in [&a, &b] {
        q.exprs().try_for_each(|e| leaves.read(e))?;
    }
    let columns = leaves.candidates(table)?;

    let mut best: Option<(usize, Witness)> = None;
    let mut pick = vec![0; columns.len()];
    loop {
        let chosen = || {
            columns
                .iter()
                .zip(&pick)
                .map(|((name, values), &i)| (name, &values[i]))
        };
        let length: usize = chosen().map(|(_, cell)| cell.0.len()).sum();
        if best.as_ref().is_none_or(|(shortest, _)| length < *shortest) {
            let row: Vec<(&str, eval::Val)> =
                chosen().map(|(n, cell)| (n.as_str(), cell.1)).collect();
            let eval = Eval {
                row: &row,
                decimals_are_doubles: dialect == Dialect::Sqlite,
            };
            if let (Some(ra), Some(rb)) = (a.run(&eval), b.run(&eval)) {
                if ra != rb {
                    let witness = Witness {
                        table: a.table.clone(),
                        cells: chosen()
                            .map(|(n, cell)| (n.clone(), cell.0.clone()))
                            .collect(),
                        a: ra,
                        b: rb,
                    };
                    best = Some((length, witness));
                }
            }
        }
        // The next row, as an odometer over each column's values.
        let Some(next) = (0..pick.len()).find(|&c| pick[c] + 1 < columns[c].1.len()) else {
            return best.map(|(_, w)| w);
        };
        pick[..next].fill(0);
        pick[next] += 1;
    }
}

#[cfg(test)]
mod tests;
