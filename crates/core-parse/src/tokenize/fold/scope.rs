//! Walks over the resolved model the fold rules share: stages, derived tables, base tables, and
//! the expressions and column references inside a stage.

use std::collections::HashMap;

use crate::model::stage::RelationRef;
use crate::model::{ColumnRef, Expr, From, Relation, SourceId, Stage};

/// Every stage of the relation tree, derived tables included.
pub(super) fn each_stage(r: &Relation, f: &mut dyn FnMut(&Stage)) {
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

/// Each derived table in `from`, with its source id.
pub(super) fn each_derived_source(from: &From, f: &mut dyn FnMut(SourceId, &Relation)) {
    match from {
        From::Relation(RelationRef::Derived {
            subquery,
            source_id,
            ..
        }) => f(*source_id, subquery),
        From::Relation(_) => {}
        From::Join(j) => {
            each_derived_source(&j.left, f);
            each_derived_source(&j.right, f);
        }
    }
}

/// Each base table's source id and schema key.
pub(super) fn base_tables(from: &From, out: &mut HashMap<SourceId, String>) {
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
pub(super) fn for_each_column(e: &Expr, f: &mut dyn FnMut(&ColumnRef)) {
    walk(e, &mut |x| {
        if let Expr::Column(c) = x {
            f(c);
        }
    });
}

/// `e` and every expression inside it, not looking into a subquery, which has its own stage.
pub(super) fn walk(e: &Expr, f: &mut dyn FnMut(&Expr)) {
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
