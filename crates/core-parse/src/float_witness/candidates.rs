//! Which rows the search tries (D4).

use super::eval::Val;
use crate::model::{Expr, Literal, Type};
use crate::schema::Table;

/// Values with short decimal forms that expose rounding (D4). Short, because the row is shown as
/// text and typed into an engine, which need not read a 17-digit literal to the nearest double.
const DOUBLES: [&str; 15] = [
    "0",
    "1",
    "-1",
    "2",
    "3",
    "10",
    "0.1",
    "0.2",
    "0.3",
    "0.5",
    "0.7",
    "1e16",
    "-1e16",
    "1e-16",
    "9007199254740992",
];
/// What an integer column takes: whole values every engine compares with a double the same way.
const INTEGERS: [&str; 6] = ["0", "1", "-1", "2", "3", "10"];
/// The most columns and the most distinct literals a pair may read (D4).
const MOST: usize = 4;
/// The longest literal that is used as a cell: one a double holds to the digit.
const DIGITS: usize = 15;

/// A value a column takes, as the text shown and typed into an engine.
pub(super) type Cell = (String, Val);

/// The columns and number literals a pair reads, in order of first appearance.
#[derive(Default)]
pub(super) struct Leaves {
    columns: Vec<String>,
    literals: Vec<String>,
}

impl Leaves {
    /// `None` for an expression the evaluator has no rule for.
    pub(super) fn read(&mut self, e: &Expr) -> Option<()> {
        let (list, item) = match e {
            Expr::Column(c) => (&mut self.columns, c.name.normalized()),
            Expr::Literal(Literal::Number(n)) => (&mut self.literals, n.clone()),
            Expr::Unary { expr, .. } => return self.read(expr),
            Expr::Binary { left, right, .. } => {
                self.read(left)?;
                return self.read(right);
            }
            _ => return None,
        };
        if !list.contains(&item) {
            list.push(item);
        }
        Some(())
    }

    /// Each column with the values it takes, or `None` for a pair outside D2 and D4. A double
    /// column also takes the pair's own literals.
    pub(super) fn candidates(&self, table: &Table) -> Option<Vec<(String, Vec<Cell>)>> {
        if self.columns.is_empty() || self.columns.len() > MOST || self.literals.len() > MOST {
            return None;
        }
        let mut doubles: Vec<Cell> = Vec::new();
        let short = |t: &&str| t.bytes().filter(u8::is_ascii_digit).count() <= DIGITS;
        let literals = self.literals.iter().map(String::as_str).filter(short);
        for text in DOUBLES.into_iter().chain(literals) {
            let x: f64 = text.parse().ok().filter(|x: &f64| x.is_finite())?;
            if !doubles.iter().any(|(_, v)| *v == Val::Double(x)) {
                doubles.push((text.to_string(), Val::Double(x)));
            }
        }
        let integers: Vec<Cell> = INTEGERS
            .iter()
            .map(|t| Some((t.to_string(), Val::Int(t.parse().ok()?))))
            .collect::<Option<_>>()?;
        self.columns
            .iter()
            .map(|name| {
                let column = table
                    .columns
                    .iter()
                    .find(|c| c.name.normalized() == *name)?;
                let values = match column.ty {
                    Type::Float if column.double => doubles.clone(),
                    Type::Integer => integers.clone(),
                    _ => return None,
                };
                Some((name.clone(), values))
            })
            .collect()
    }
}
