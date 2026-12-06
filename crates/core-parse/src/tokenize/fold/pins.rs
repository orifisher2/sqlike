//! Pinned values (UR19d step 3): with `WHERE col = 10`, arithmetic over `col` elsewhere in the
//! stage is done on the client, so `DEPTNO + 1` reaches the server as the constant 11. The server
//! already carries a pin to a bare `col` itself; what it cannot do is arithmetic on a hidden
//! value. A bare `col` is left as written, so the two queries of a pair keep their shapes.
//!
//! Which references are pinned is decided on the model `core-parse` resolves (which source each
//! binds to); the arithmetic is done on the parse tree, where expressions have positions.

use std::collections::{HashMap, HashSet};

use super::super::Lines;
use super::joins::{join_pins, row_for_row};
use super::scope::{base_tables, each_derived_source, for_each_column, walk};
use crate::model::expr::BinaryOp;
use crate::model::{
    resolve_with, translate, Analyzed, Binding, ColumnRef, Expr, From, Literal, Relation, SourceId,
    Stage, TableName,
};
use crate::parser::ast::{DataType, Statement};
use crate::schema::Schema;
use crate::Dialect;

/// `sql` with step 3 applied, or `sql` unchanged.
pub(super) fn fold(sql: &str, schema: Option<&str>, dialect: Dialect) -> String {
    let pinned = schema
        .and_then(|ddl| pinned_references(sql, ddl, dialect))
        .unwrap_or_default();
    super::arith::fold(sql, dialect, &pinned)
}

/// The start byte of each reference to a pinned column, with the column's value.
fn pinned_references(sql: &str, ddl: &str, dialect: Dialect) -> Option<HashMap<usize, i32>> {
    let ints = integer_columns(ddl, dialect);
    if ints.is_empty() {
        return None;
    }
    let [stmt]: [Statement; 1] = crate::parser::parse(sql, dialect).ok()?.try_into().ok()?;
    let Analyzed::Query(query) = translate(&stmt) else {
        return None;
    };
    let schema = Schema::from_ddl_with(ddl, dialect).ok()?;
    let resolved = resolve_with(query, Some(&schema), dialect).ok()?;
    let lines = Lines::of(sql);
    let mut out = HashMap::new();
    let mut found = Vec::new();
    visit(&resolved.query().body, &ints, &HashMap::new(), &mut found);
    for ((line, column), value) in found {
        out.insert(lines.byte_at(sql, line, column), value);
    }
    Some(out)
}

/// The columns declared exactly `INTEGER` (also spelled `INT` or `INT4`), as `table.column` keys.
/// A literal that fits 32 bits is an `INTEGER` on Postgres, so only these columns can be replaced
/// by one without changing a type; `BIGINT` and `SMALLINT` cannot.
fn integer_columns(ddl: &str, dialect: Dialect) -> HashSet<(String, String)> {
    let Ok(stmts) = crate::parser::parse(ddl, dialect) else {
        return HashSet::new();
    };
    let mut out = HashSet::new();
    for stmt in &stmts {
        let Statement::CreateTable(t) = stmt else {
            continue;
        };
        let table = TableName::from_object_name(&t.name).key();
        for c in &t.columns {
            if matches!(
                c.data_type,
                DataType::Int(None) | DataType::Integer(None) | DataType::Int4(None)
            ) {
                let column = crate::model::Name::from_ident(&c.name).normalized();
                out.insert((table.clone(), column));
            }
        }
    }
    out
}

/// The pinned references of `r` and of every stage inside it, top down: a derived table on one side
/// of an inner join takes the pins the join's `ON` puts on its output columns (`injected`).
fn visit(
    r: &Relation,
    ints: &HashSet<(String, String)>,
    injected: &HashMap<String, i32>,
    out: &mut Vec<((u64, u64), i32)>,
) {
    match r {
        Relation::Stage(stage) => {
            out.extend(pinned(stage, ints, injected));
            let joined = join_pins(stage, ints);
            let none = HashMap::new();
            if let Some(from) = &stage.from {
                each_derived_source(from, &mut |id, subquery| {
                    visit(subquery, ints, joined.get(&id).unwrap_or(&none), out);
                });
            }
        }
        Relation::SetOp(op) => {
            visit(&op.left, ints, &HashMap::new(), out);
            visit(&op.right, ints, &HashMap::new(), out);
        }
    }
}

/// The references to a pinned column of `stage`, with its value: in the projection and in the
/// other `WHERE` conjuncts, not in `GROUP BY`, `ORDER BY` or `DISTINCT ON`, where an integer
/// literal is a column position. `injected` pins output columns from an enclosing join, for the
/// projection only.
fn pinned(
    stage: &Stage,
    ints: &HashSet<(String, String)>,
    injected: &HashMap<String, i32>,
) -> Vec<((u64, u64), i32)> {
    // A window's own ORDER BY or PARTITION BY would take a literal differently; leave the stage.
    let mut windowed = !stage.windows.is_empty();
    for p in &stage.projection {
        walk(&p.expr, &mut |e| windowed |= e.is_window());
    }
    if windowed {
        return Vec::new();
    }
    let (pins, pin_at) = stage_pins(stage, ints);
    let mut projected = pins.clone();
    if !injected.is_empty() && row_for_row(stage) {
        let mut tables = HashMap::new();
        if let Some(from) = &stage.from {
            base_tables(from, &mut tables);
        }
        for item in &stage.projection {
            let Expr::Column(c) = &item.expr else {
                continue;
            };
            let name = item.alias.as_ref().unwrap_or(&c.name).normalized();
            let (Some(v), Some(Binding::Source { source, column })) =
                (injected.get(&name), &c.binding)
            else {
                continue;
            };
            if tables
                .get(source)
                .is_some_and(|t| ints.contains(&(t.clone(), column.to_lowercase())))
            {
                projected.insert((*source, column.clone()), *v);
            }
        }
    }
    let mut out = Vec::new();
    let others = stage
        .filter
        .iter()
        .enumerate()
        .filter(|(i, _)| !pin_at.contains(i))
        .map(|(_, e)| e);
    for p in &stage.projection {
        for_each_column(&p.expr, &mut |c| {
            if let Some(v) = value_of(&projected, c) {
                out.push(((c.span.start.line, c.span.start.column), v));
            }
        });
    }
    for e in others {
        for_each_column(e, &mut |c| {
            if let Some(v) = value_of(&pins, c) {
                out.push(((c.span.start.line, c.span.start.column), v));
            }
        });
    }
    out
}

type Pins = HashMap<(SourceId, String), i32>;

/// The columns every row of `stage` holds one value in, by source and column, and which of its
/// `WHERE` conjuncts say so. A pin is a conjunct `col = n` on a column declared `INTEGER`, or an
/// output column of a derived table that is pinned inside it (UR19d step 5).
pub(super) fn stage_pins(
    stage: &Stage,
    ints: &HashSet<(String, String)>,
) -> (Pins, HashSet<usize>) {
    let mut tables = HashMap::new();
    let mut pins: HashMap<(SourceId, String), Option<i32>> = HashMap::new();
    if let Some(from) = &stage.from {
        base_tables(from, &mut tables);
        each_derived_source(from, &mut |id, subquery| {
            for (name, value) in output_pins(subquery, ints) {
                pins.insert((id, name), Some(value));
            }
        });
    }
    let mut pin_at = HashSet::new();
    for (i, conjunct) in stage.filter.iter().enumerate() {
        let Some((Binding::Source { source, column }, value)) = pin(conjunct) else {
            continue;
        };
        let Some(table) = tables.get(source) else {
            continue;
        };
        if !ints.contains(&(table.clone(), column.to_lowercase())) {
            continue;
        }
        // Two different pins on one column: leave it; the stage is empty, and that is not ours.
        let entry = pins.entry((*source, column.clone())).or_insert(Some(value));
        if *entry != Some(value) {
            *entry = None;
        }
        pin_at.insert(i);
    }
    let pins = pins
        .into_iter()
        .filter_map(|(k, v)| Some((k, v?)))
        .collect();
    (pins, pin_at)
}

/// The output columns of `r` that hold one value in every row it yields, by name: a projected
/// pinned column, under its alias or its own name, or every pinned column of a lone source under
/// `*`. A set operation is left alone, its branches would each need the pin.
fn output_pins(r: &Relation, ints: &HashSet<(String, String)>) -> HashMap<String, i32> {
    let Relation::Stage(stage) = r else {
        return HashMap::new();
    };
    let (pins, _) = stage_pins(stage, ints);
    let mut out = HashMap::new();
    for item in &stage.projection {
        match (&item.alias, &item.expr) {
            (alias, Expr::Column(c)) => {
                if let Some(v) = value_of(&pins, c) {
                    let name = alias.as_ref().unwrap_or(&c.name).normalized();
                    out.insert(name, v);
                }
            }
            (
                None,
                Expr::Wildcard {
                    qualifier: None, ..
                },
            ) if matches!(stage.from, Some(From::Relation(_))) => {
                out.extend(pins.iter().map(|((_, column), v)| (column.clone(), *v)));
            }
            _ => {}
        }
    }
    out
}

pub(super) fn value_of(pins: &Pins, c: &ColumnRef) -> Option<i32> {
    match &c.binding {
        Some(Binding::Source { source, column }) => pins.get(&(*source, column.clone())).copied(),
        _ => None,
    }
}

/// `col = n` or `n = col`, with `n` an integer literal that fits 32 bits.
fn pin(e: &Expr) -> Option<(&Binding, i32)> {
    let Expr::Binary {
        op: BinaryOp::Eq,
        left,
        right,
    } = e
    else {
        return None;
    };
    let ((Expr::Column(c), Expr::Literal(Literal::Number(n)))
    | (Expr::Literal(Literal::Number(n)), Expr::Column(c))) = (&**left, &**right)
    else {
        return None;
    };
    Some((c.binding.as_ref()?, n.parse().ok()?))
}

#[cfg(test)]
pub(super) mod tests {
    use super::fold;
    use crate::Dialect;

    const DDL: &str = "CREATE TABLE emp (empno INT PRIMARY KEY, deptno INTEGER, sal BIGINT, \
                       mgr SMALLINT, name TEXT)";

    pub(in crate::tokenize::fold) fn pg(sql: &str) -> String {
        fold(sql, Some(DDL), Dialect::Postgres)
    }

    #[test]
    fn arithmetic_over_a_pinned_column_is_done() {
        assert_eq!(
            pg("SELECT deptno, deptno + 1, empno + deptno FROM emp WHERE deptno = 10"),
            "SELECT deptno, 11, empno + deptno FROM emp WHERE deptno = 10"
        );
        assert_eq!(
            pg("SELECT empno FROM emp WHERE 7 = deptno AND empno > deptno * 2"),
            "SELECT empno FROM emp WHERE 7 = deptno AND empno > 14"
        );
    }

    /// UR19d step 5: a pin inside a derived table holds for its output column outside.
    #[test]
    fn a_pin_carries_out_of_a_derived_table() {
        assert_eq!(
            pg("SELECT * FROM (SELECT * FROM emp WHERE deptno = 10) AS t WHERE deptno + 5 > empno"),
            "SELECT * FROM (SELECT * FROM emp WHERE deptno = 10) AS t WHERE 15 > empno"
        );
        assert_eq!(
            pg("SELECT d + 1 FROM (SELECT deptno AS d FROM emp WHERE deptno = 10) AS t"),
            "SELECT 11 FROM (SELECT deptno AS d FROM emp WHERE deptno = 10) AS t"
        );
    }

    /// A union's branches, two sources under `*`, a computed column, a wider type: no pin.
    #[test]
    fn what_does_not_carry_out_stays() {
        // The computed column folds inside (step 3), but carries no pin out: `d + 1` stays.
        assert_eq!(
            pg("SELECT d + 1 FROM (SELECT deptno + 0 AS d FROM emp WHERE deptno = 10) AS t"),
            "SELECT d + 1 FROM (SELECT 10 AS d FROM emp WHERE deptno = 10) AS t"
        );
        for sql in [
            "SELECT deptno + 1 FROM (SELECT deptno FROM emp WHERE deptno = 10 UNION ALL SELECT deptno FROM emp) AS t",
            "SELECT deptno + 1 FROM (SELECT * FROM emp AS a, emp AS b WHERE a.deptno = 10) AS t (deptno)",
            "SELECT s + 1 FROM (SELECT sal AS s FROM emp WHERE sal = 10) AS t",
        ] {
            assert_eq!(pg(sql), sql, "{sql}");
        }
    }

    /// A bare column, other widths, a position, a window, a second pin, a subquery, an `OR`.
    #[test]
    fn what_could_change_a_shape_a_type_or_a_meaning_stays() {
        for sql in [
            "SELECT deptno FROM emp WHERE deptno = 10",
            "SELECT sal + 1 FROM emp WHERE sal = 10",
            "SELECT mgr + 1 FROM emp WHERE mgr = 10",
            "SELECT deptno + 1 FROM emp WHERE deptno = 3000000000",
            "SELECT count(*) FROM emp WHERE deptno = 10 GROUP BY deptno + 1 ORDER BY deptno + 1",
            "SELECT deptno + 1, sum(sal) OVER (ORDER BY deptno) FROM emp WHERE deptno = 10",
            "SELECT deptno + 1 FROM emp WHERE deptno = 10 AND deptno = 20",
            "SELECT (SELECT max(e.deptno + 1) FROM emp AS e) FROM emp WHERE deptno = 10",
            "SELECT deptno + 1 FROM emp WHERE deptno = 10 OR empno = 1",
            "SELECT deptno + 2147483647 FROM emp WHERE deptno = 10",
        ] {
            assert_eq!(pg(sql), sql, "{sql}");
        }
        assert_eq!(
            fold(
                "SELECT deptno + 1 FROM emp WHERE deptno = 10",
                None,
                Dialect::Postgres
            ),
            "SELECT deptno + 1 FROM emp WHERE deptno = 10",
            "no schema, no types"
        );
    }
}
