//! Which `WHERE` conjuncts pin a column: `col = n`, and what is TRUE exactly when such a conjunct
//! is (UR19d steps 3 and 4).

use crate::model::expr::{BinaryOp, UnaryOp};
use crate::model::{Binding, Expr, Literal};

/// The pin a whole `WHERE` conjunct guarantees: every row it keeps has `col = n`. Besides `col = n`
/// itself (UR19d step 4), through what is TRUE exactly when its part is: `p IS TRUE`, which the
/// model reads as `CASE WHEN p THEN TRUE ELSE FALSE END`, and `A OR B` with `A` certainly FALSE,
/// which is `B` under three-valued logic. Nothing is rewritten; only where the pin comes from.
pub(super) fn conjunct_pin(e: &Expr) -> Option<(&Binding, i32)> {
    if let Some(p) = pin(e) {
        return Some(p);
    }
    match e {
        Expr::Case {
            operand: None,
            whens,
            else_branch: Some(otherwise),
            ..
        } => match (whens.as_slice(), &**otherwise) {
            ([(p, Expr::Literal(Literal::Bool(true)))], Expr::Literal(Literal::Bool(false))) => {
                conjunct_pin(p)
            }
            _ => None,
        },
        Expr::Binary {
            op: BinaryOp::Or,
            left,
            right,
        } if certainly_false(left) => conjunct_pin(right),
        Expr::Binary {
            op: BinaryOp::Or,
            left,
            right,
        } if certainly_false(right) => conjunct_pin(left),
        _ => None,
    }
}

/// Whether `e` is FALSE on every row, never TRUE nor NULL: a literal FALSE, a literal other than
/// NULL tested `IS NULL`, or an `AND` with such a side. A column tested `IS NULL` can be TRUE.
fn certainly_false(e: &Expr) -> bool {
    match e {
        Expr::Literal(Literal::Bool(false)) => true,
        Expr::Unary {
            op: UnaryOp::IsNull,
            expr,
            ..
        } => matches!(&**expr, Expr::Literal(l) if !matches!(l, Literal::Null)),
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => certainly_false(left) || certainly_false(right),
        _ => false,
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
mod tests {
    use super::super::pins::tests::pg;

    /// UR19d step 4: a pin under `IS TRUE`, or beside a certainly FALSE term of an `OR`.
    #[test]
    fn a_pin_is_found_through_is_true_and_a_false_or() {
        assert_eq!(
            pg("SELECT deptno + 1 FROM emp WHERE deptno IS NULL AND 10 IS NULL OR deptno = 10 IS TRUE"),
            "SELECT 11 FROM emp WHERE deptno IS NULL AND 10 IS NULL OR deptno = 10 IS TRUE"
        );
        assert_eq!(
            pg("SELECT deptno + 1 FROM emp WHERE deptno = 10 IS TRUE"),
            "SELECT 11 FROM emp WHERE deptno = 10 IS TRUE"
        );
    }

    /// A column `IS NULL` can be TRUE; `IS NOT TRUE` and `NOT` keep other rows; `IS FALSE` too.
    #[test]
    fn what_does_not_guarantee_the_pin_stays() {
        for sql in [
            "SELECT deptno + 1 FROM emp WHERE deptno IS NULL OR deptno = 10",
            "SELECT deptno + 1 FROM emp WHERE deptno = 10 IS NOT TRUE",
            "SELECT deptno + 1 FROM emp WHERE NOT (deptno = 10 IS TRUE)",
            "SELECT deptno + 1 FROM emp WHERE deptno = 10 IS FALSE",
            "SELECT deptno + 1 FROM emp WHERE NULL IS NULL OR deptno = 10",
        ] {
            assert_eq!(pg(sql), sql, "{sql}");
        }
    }
}
