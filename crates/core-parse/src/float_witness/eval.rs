//! One simple query on one row, in the arithmetic the engines use for 8-byte floats.
//!
//! Every refusal is a `None`: a shape, operator or mix of types whose result the six engines were
//! not measured to agree on (`docs/phase-fl2-float-witness.md`, D3).

use crate::model::expr::{BinaryOp, UnaryOp};
use crate::model::{Expr, Literal};

/// A value in a row or an expression's result.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Val {
    Int(i64),
    Double(f64),
    /// A decimal literal, as the double nearest to it. Exact on every engine but SQLite until it
    /// meets a double, so it never takes part in arithmetic with anything else.
    Decimal(f64),
    Bool(bool),
}

/// Integers a double holds exactly, so converting one loses nothing on any engine.
const EXACT: i64 = 1 << 53;

impl Val {
    /// The value as a double operand, or `None` for one that is not a number a double holds.
    fn double(self) -> Option<f64> {
        match self {
            Val::Double(x) | Val::Decimal(x) => Some(x),
            Val::Int(i) if i.abs() <= EXACT => Some(i as f64),
            Val::Int(_) | Val::Bool(_) => None,
        }
    }

    fn is_double(self) -> bool {
        matches!(self, Val::Double(_))
    }

    /// The value of an output column, compared as a number: `-0` is `0`, and `1` is `1.0`.
    pub(super) fn output(self) -> Option<f64> {
        match self {
            Val::Bool(_) => None,
            v => v.double(),
        }
    }
}

pub(super) struct Eval<'a> {
    /// The row: each column's value, by normalized name. At most four.
    pub row: &'a [(&'a str, Val)],
    /// SQLite reads a decimal literal as a double (FL1 D2).
    pub decimals_are_doubles: bool,
}

impl Eval<'_> {
    pub(super) fn value(&self, e: &Expr) -> Option<Val> {
        match e {
            Expr::Column(c) => {
                let name = c.name.normalized();
                Some(self.row.iter().find(|(column, _)| *column == name)?.1)
            }
            Expr::Literal(Literal::Number(n)) => self.number(n),
            Expr::Unary { op, expr, .. } => match (op, self.value(expr)?) {
                (UnaryOp::Not, Val::Bool(b)) => Some(Val::Bool(!b)),
                (UnaryOp::Minus, Val::Double(x)) => Some(Val::Double(-x)),
                (UnaryOp::Minus, Val::Decimal(x)) => Some(Val::Decimal(-x)),
                (UnaryOp::Minus, Val::Int(i)) => Some(Val::Int(i.checked_neg()?)),
                _ => None,
            },
            Expr::Binary { op, left, right } => {
                let (l, r) = (self.value(left)?, self.value(right)?);
                match op {
                    BinaryOp::And | BinaryOp::Or => match (l, r) {
                        (Val::Bool(a), Val::Bool(b)) => Some(Val::Bool(match op {
                            BinaryOp::And => a && b,
                            _ => a || b,
                        })),
                        _ => None,
                    },
                    BinaryOp::Plus | BinaryOp::Minus | BinaryOp::Multiply => arithmetic(*op, l, r),
                    _ => compare(*op, l, r),
                }
            }
            _ => None,
        }
    }

    fn number(&self, text: &str) -> Option<Val> {
        if let Ok(i) = text.parse::<i64>() {
            return Some(Val::Int(i));
        }
        let x = text.parse::<f64>().ok().filter(|x| x.is_finite())?;
        Some(if self.decimals_are_doubles {
            Val::Double(x)
        } else {
            Val::Decimal(x)
        })
    }
}

/// `+`, `-` or `*` where one operand is a double, so every engine computes it in doubles. Exact
/// arithmetic (two integers, an integer and a decimal) is typed differently by each dialect and is
/// refused.
fn arithmetic(op: BinaryOp, l: Val, r: Val) -> Option<Val> {
    if !(l.is_double() || r.is_double()) {
        return None;
    }
    let (a, b) = (l.double()?, r.double()?);
    let x = match op {
        BinaryOp::Plus => a + b,
        BinaryOp::Minus => a - b,
        _ => a * b,
    };
    x.is_finite().then_some(Val::Double(x))
}

/// A comparison of two integers, or of a double with any number. An integer against a decimal
/// literal is exact on five engines and a double comparison on SQLite, and is refused.
fn compare(op: BinaryOp, l: Val, r: Val) -> Option<Val> {
    let ordering = match (l, r) {
        (Val::Int(a), Val::Int(b)) => a.cmp(&b),
        _ if l.is_double() || r.is_double() => l.double()?.partial_cmp(&r.double()?)?,
        _ => return None,
    };
    Some(Val::Bool(match op {
        BinaryOp::Eq => ordering.is_eq(),
        BinaryOp::NotEq => ordering.is_ne(),
        BinaryOp::Lt => ordering.is_lt(),
        BinaryOp::LtEq => ordering.is_le(),
        BinaryOp::Gt => ordering.is_gt(),
        BinaryOp::GtEq => ordering.is_ge(),
        _ => return None,
    }))
}
