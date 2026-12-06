//! Pins across an inner join (UR19d step 6): a derived table on one side of a single `INNER JOIN`
//! whose `ON` equates one of its output columns with a pinned column takes that pin.

use std::collections::{HashMap, HashSet};

use super::pins::{stage_pins, value_of};
use super::scope::each_derived_source;
use crate::model::expr::BinaryOp;
use crate::model::stage::{Distinct, JoinConstraint, JoinKind};
use crate::model::{Binding, Expr, From, SourceId, Stage};

/// UR19d step 6: with a single `INNER JOIN` whose `ON` says `x = y`, `x` pinned and `y` an output
/// column of a derived table on the other side, every row of that table the join keeps has `y`
/// at `x`'s value; rows with another `y` are dropped by the join whatever else they hold. By
/// derived table's source id, its output columns pinned that way.
pub(super) fn join_pins(
    stage: &Stage,
    ints: &HashSet<(String, String)>,
) -> HashMap<SourceId, HashMap<String, i32>> {
    let mut out: HashMap<SourceId, HashMap<String, i32>> = HashMap::new();
    let Some(From::Join(j)) = &stage.from else {
        return out;
    };
    let (JoinKind::Inner, From::Relation(_), From::Relation(_), JoinConstraint::On(on, _)) =
        (j.kind, &j.left, &j.right, &j.constraint)
    else {
        return out;
    };
    let mut derived = HashSet::new();
    each_derived_source(&From::Join(j.clone()), &mut |id, _| {
        derived.insert(id);
    });
    let (pins, _) = stage_pins(stage, ints);
    let mut conjuncts = Vec::new();
    and_terms(on, &mut conjuncts);
    for c in conjuncts {
        let Expr::Binary {
            op: BinaryOp::Eq,
            left,
            right,
        } = c
        else {
            continue;
        };
        let (Expr::Column(a), Expr::Column(b)) = (&**left, &**right) else {
            continue;
        };
        for (x, y) in [(a, b), (b, a)] {
            let (Some(v), Some(Binding::Source { source, column })) =
                (value_of(&pins, x), &y.binding)
            else {
                continue;
            };
            if derived.contains(source) {
                out.entry(*source).or_default().insert(column.clone(), v);
            }
        }
    }
    out
}

fn and_terms<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
    match e {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            and_terms(left, out);
            and_terms(right, out);
        }
        _ => out.push(e),
    }
}

/// Whether every row `stage` yields is one row of its sources, unchanged in number and order:
/// no grouping, aggregate, window, `DISTINCT`, `LIMIT` or `OFFSET`. Only then does folding its
/// projection for some of its rows leave the rows it yields as they were.
pub(super) fn row_for_row(stage: &Stage) -> bool {
    stage.grouping.is_none()
        && stage.having.is_empty()
        && matches!(stage.distinct, Distinct::No)
        && stage.limit.is_none()
        && stage.offset.is_none()
        && stage.windows.is_empty()
        && !stage
            .projection
            .iter()
            .any(|p| p.expr.contains_aggregate_or_window())
}

#[cfg(test)]
mod tests {
    use super::super::pins::tests::pg;

    /// UR19d step 6: a pin crosses an inner join's `ON` into the derived table on the other side,
    /// for that table's projection.
    #[test]
    fn a_pin_crosses_an_inner_join_into_a_derived_table() {
        assert_eq!(
            pg(
                "SELECT t1.f FROM (SELECT empno FROM emp WHERE empno = 10) AS t0 \
                INNER JOIN (SELECT deptno, deptno + 5 AS f FROM emp) AS t1 ON t0.empno = t1.deptno"
            ),
            "SELECT t1.f FROM (SELECT empno FROM emp WHERE empno = 10) AS t0 \
                INNER JOIN (SELECT deptno, 15 AS f FROM emp) AS t1 ON t0.empno = t1.deptno"
        );
    }

    /// An outer join, a table that groups or limits, a pin in its `WHERE`, a third source: stays.
    #[test]
    fn what_a_join_does_not_pin_stays() {
        for sql in [
            "SELECT t1.f FROM (SELECT empno FROM emp WHERE empno = 10) AS t0 \
             LEFT JOIN (SELECT deptno, deptno + 5 AS f FROM emp) AS t1 ON t0.empno = t1.deptno",
            "SELECT t1.f FROM (SELECT empno FROM emp WHERE empno = 10) AS t0 \
             INNER JOIN (SELECT deptno, deptno + 5 AS f FROM emp LIMIT 3) AS t1 ON t0.empno = t1.deptno",
            "SELECT t1.f FROM (SELECT empno FROM emp WHERE empno = 10) AS t0 \
             INNER JOIN (SELECT DISTINCT deptno, deptno + 5 AS f FROM emp) AS t1 ON t0.empno = t1.deptno",
            "SELECT t1.deptno FROM (SELECT empno FROM emp WHERE empno = 10) AS t0 \
             INNER JOIN (SELECT deptno FROM emp WHERE deptno + 5 > 1) AS t1 ON t0.empno = t1.deptno",
            "SELECT t1.f FROM (SELECT empno FROM emp WHERE empno = 10) AS t0 \
             INNER JOIN (SELECT deptno, deptno + 5 AS f FROM emp) AS t1 ON t0.empno = t1.deptno \
             INNER JOIN emp AS e ON e.empno = t1.deptno",
            "SELECT t1.f FROM (SELECT empno FROM emp WHERE empno = 10) AS t0 \
             INNER JOIN (SELECT sal, sal + 5 AS f FROM emp) AS t1 ON t0.empno = t1.sal",
        ] {
            assert_eq!(pg(sql), sql, "{sql}");
        }
    }
}
