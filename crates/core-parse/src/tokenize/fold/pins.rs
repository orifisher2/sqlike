//! Pinned values (UR19d step 3): with `WHERE col = 10`, arithmetic over `col` elsewhere in the
//! stage is done on the client, so `DEPTNO + 1` reaches the server as the constant 11. The server
//! already carries a pin to a bare `col` itself; what it cannot do is arithmetic on a hidden
//! value. A bare `col` is left as written, so the two queries of a pair keep their shapes.
//!
//! Which references are pinned is decided on the model `core-parse` resolves (which source each
//! binds to); the arithmetic is done on the parse tree, where expressions have positions.

use std::collections::{HashMap, HashSet};

use super::super::Lines;
use crate::model::expr::BinaryOp;
use crate::model::stage::RelationRef;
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
    each_stage(&resolved.query().body, &mut |stage| {
        for ((line, column), value) in pinned(stage, &ints) {
            out.insert(lines.byte_at(sql, line, column), value);
        }
    });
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

/// Every stage of the relation tree, derived tables included.
fn each_stage(r: &Relation, f: &mut dyn FnMut(&Stage)) {
    match r {
        Relation::Stage(s) => {
            f(s);
            if let Some(from) = &s.from {
                each_derived(from, &mut |d| each_stage(d, f));
            }
        }
        Relation::SetOp(op) => {
            each_stage(&op.left, f);
            each_stage(&op.right, f);
        }
    }
}

fn each_derived(from: &From, f: &mut dyn FnMut(&Relation)) {
    match from {
        From::Relation(RelationRef::Derived { subquery, .. }) => f(subquery),
        From::Relation(_) => {}
        From::Join(j) => {
            each_derived(&j.left, f);
            each_derived(&j.right, f);
        }
    }
}

/// The references to a pinned column of `stage`, with its value: in the projection and in the
/// other `WHERE` conjuncts, not in `GROUP BY`, `ORDER BY` or `DISTINCT ON`, where an integer
/// literal is a column position.
fn pinned(stage: &Stage, ints: &HashSet<(String, String)>) -> Vec<((u64, u64), i32)> {
    // A window's own ORDER BY or PARTITION BY would take a literal differently; leave the stage.
    let mut windowed = !stage.windows.is_empty();
    for p in &stage.projection {
        walk(&p.expr, &mut |e| windowed |= e.is_window());
    }
    if windowed {
        return Vec::new();
    }
    let mut tables = HashMap::new();
    if let Some(from) = &stage.from {
        base_tables(from, &mut tables);
    }
    let mut pins: HashMap<(SourceId, String), Option<i32>> = HashMap::new();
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
    let value_of = |c: &ColumnRef| match &c.binding {
        Some(Binding::Source { source, column }) => {
            pins.get(&(*source, column.clone())).copied()?
        }
        _ => None,
    };
    let mut out = Vec::new();
    let others = stage
        .filter
        .iter()
        .enumerate()
        .filter(|(i, _)| !pin_at.contains(i))
        .map(|(_, e)| e);
    for e in stage.projection.iter().map(|p| &p.expr).chain(others) {
        for_each_column(e, &mut |c| {
            if let Some(v) = value_of(c) {
                out.push(((c.span.start.line, c.span.start.column), v));
            }
        });
    }
    out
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

/// Each base table's source id and schema key.
fn base_tables(from: &From, out: &mut HashMap<SourceId, String>) {
    match from {
        From::Relation(RelationRef::BaseTable {
            name, source_id, ..
        }) => {
            out.insert(*source_id, name.key());
        }
        From::Relation(_) => {}
        From::Join(j) => {
            base_tables(&j.left, out);
            base_tables(&j.right, out);
        }
    }
}

/// Every column reference in `e`.
fn for_each_column(e: &Expr, f: &mut dyn FnMut(&ColumnRef)) {
    walk(e, &mut |x| {
        if let Expr::Column(c) = x {
            f(c);
        }
    });
}

/// `e` and every expression inside it, not looking into a subquery, which has its own stage.
fn walk(e: &Expr, f: &mut dyn FnMut(&Expr)) {
    f(e);
    match e {
        Expr::Binary { left, right, .. } => {
            walk(left, f);
            walk(right, f);
        }
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } | Expr::InSubquery { expr, .. } => {
            walk(expr, f)
        }
        Expr::Function { args, .. } | Expr::Tuple(args) => args.iter().for_each(|a| walk(a, f)),
        Expr::Case {
            operand,
            whens,
            else_branch,
            ..
        } => {
            operand.iter().for_each(|o| walk(o, f));
            for (w, t) in whens {
                walk(w, f);
                walk(t, f);
            }
            else_branch.iter().for_each(|e| walk(e, f));
        }
        Expr::InList { expr, list, .. } => {
            walk(expr, f);
            list.iter().for_each(|x| walk(x, f));
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            walk(expr, f);
            walk(low, f);
            walk(high, f);
        }
        Expr::Column(_)
        | Expr::Literal(_)
        | Expr::Exists { .. }
        | Expr::ScalarSubquery(..)
        | Expr::Wildcard { .. }
        | Expr::Placeholder { .. }
        | Expr::Opaque { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::fold;
    use crate::Dialect;

    const DDL: &str = "CREATE TABLE emp (empno INT PRIMARY KEY, deptno INTEGER, sal BIGINT, \
                       mgr SMALLINT, name TEXT)";

    fn pg(sql: &str) -> String {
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
