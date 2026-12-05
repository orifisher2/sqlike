//! Stages and relations — the tree structure of a query.
//!
//! A [`Relation`] produces a table: either a single SELECT-style [`Stage`], or a
//! [`SetOp`] combining two relations. The FROM clause is a join *tree* (D3) so join
//! type and structure survive; set operations are their own node (D4) so every
//! `Stage` unambiguously means one SELECT.

use super::expr::{Expr, SourceId};
use super::name::{Name, Span, TableName};
use super::query::Cte;
use super::ty::Type;

/// Anything that produces a table.
#[derive(Debug, Clone)]
pub enum Relation {
    Stage(Box<Stage>),
    SetOp(Box<SetOp>),
}

/// A single SELECT-style operation. Every field always has a well-defined meaning
/// (no field's interpretation depends on another).
#[derive(Debug, Clone, Default)]
pub struct Stage {
    /// CTEs from this (sub)query's own `WITH` clause. Empty for the top-level body, whose
    /// `WITH` lives on [`Query`]; populated when a subquery carries its own `WITH`.
    pub ctes: Vec<Cte>,
    /// FROM clause; `None` for `SELECT 1` with no table.
    pub from: Option<From>,
    /// WHERE conjuncts (implicit AND between them).
    pub filter: Vec<Expr>,
    pub grouping: Option<Grouping>,
    /// Span of the `GROUP BY` keys (first key start … last key end) — lets the
    /// positional-reference rewrite locate an ordinal key. `None` when there's no `GROUP BY`.
    pub grouping_span: Option<Span>,
    /// HAVING conjuncts.
    pub having: Vec<Expr>,
    /// Span of the `HAVING` predicate (before AND-splitting) — used by the having→WHERE
    /// rewrite to relocate it.
    pub having_span: Option<Span>,
    /// `QUALIFY` conjuncts — the filter applied *after* window functions are computed.
    /// Its own field rather than folded into `having` (post-aggregation) or `filter`
    /// (pre-aggregation): the three run at different points, and a rule keyed on one of them
    /// would misread a predicate parked in the wrong one.
    pub qualify: Vec<Expr>,
    pub windows: Vec<NamedWindow>,
    pub projection: Vec<ProjItem>,
    pub distinct: Distinct,
    pub ordering: Vec<OrderKey>,
    /// `ORDER BY ALL` (DuckDB), whose keys are the output columns expanded by the translator rather
    /// than anything the user wrote. Mirrors [`Grouping::all`], and for the same reason: a rule that
    /// reasons about the *text* of the clause (a positional reference, a constant key worth
    /// dropping) has to know these keys were not spelled out, or it accuses the user of writing
    /// `ORDER BY 1` when they wrote `ORDER BY ALL`.
    pub ordering_all: bool,
    /// Span of the `ORDER BY` expressions — used by the order-by-drop rewrite to locate
    /// and delete the clause.
    pub ordering_span: Option<Span>,
    /// `FETCH … WITH TIES` keeps every row tying with the last one, so it is a different row
    /// producer from the same count spelled `ONLY`. Recorded rather than folded into `limit`,
    /// which would make the two compare equal.
    pub limit_with_ties: bool,
    pub limit: Option<Expr>,
    /// Span of the `LIMIT` count expression — lets the `exists-with-limit` rewrite locate
    /// and delete the clause. `None` for `SELECT TOP`/`FETCH` forms (no `LIMIT` keyword).
    pub limit_span: Option<Span>,
    pub offset: Option<Expr>,
}

/// `UNION` / `INTERSECT` / `EXCEPT` combining two relations, with the ORDER BY /
/// LIMIT that apply to the combined result.
#[derive(Debug, Clone)]
pub struct SetOp {
    pub op: SetOpKind,
    pub quantifier: SetQuantifier,
    pub left: Relation,
    pub right: Relation,
    pub ordering: Vec<OrderKey>,
    /// See [`Stage::ordering_all`].
    pub ordering_all: bool,
    pub ordering_span: Option<Span>,
    /// See [`Stage::limit_with_ties`].
    pub limit_with_ties: bool,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOpKind {
    Union,
    Intersect,
    Except,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetQuantifier {
    All,
    Distinct,
}

/// The FROM clause as a join tree.
#[derive(Debug, Clone)]
pub enum From {
    Relation(RelationRef),
    Join(Box<Join>),
}

#[derive(Debug, Clone)]
pub struct Join {
    pub left: From,
    pub right: From,
    pub kind: JoinKind,
    pub constraint: JoinConstraint,
    /// Span of the join as the parser reports it — the right relation through the `ON`
    /// predicate (the `JOIN`/`INNER` keyword sits just before `start`). Lets the
    /// `filter-only-join` → `EXISTS` rewrite locate the fragment to splice out.
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

#[derive(Debug, Clone)]
pub enum JoinConstraint {
    /// `ON <expr>`, with the span of the whole condition — lets the
    /// conditional-join→`UNION ALL` rewrite splice each arm in place of the `CASE`.
    On(Expr, Span),
    Using(Vec<Name>),
    Natural,
    /// No join condition (CROSS JOIN, or comma-join) — a cartesian product.
    None,
}

/// A reference to a relation in a FROM clause: a base table, a derived subquery, or a
/// table-valued function (`unnest(...)`, `generate_series(...)`, `jsonb_array_elements(...)`).
#[derive(Debug, Clone)]
pub enum RelationRef {
    BaseTable {
        name: TableName,
        alias: Option<Name>,
        /// The alias's column list, `t AS t0 (a0, b0)`: a positional rename of the table's columns
        /// (a shorter list leaves the trailing columns as they are). Mapped to the real names during
        /// resolution, which needs the schema; empty for the common `t AS t0`.
        alias_columns: Vec<Name>,
        span: Span,
        source_id: SourceId,
        binding: Option<SourceBinding>,
    },
    Derived {
        subquery: Box<Relation>,
        alias: Name,
        lateral: bool,
        source_id: SourceId,
    },
    /// A table-valued function in FROM. Its `args` are implicitly LATERAL — they may
    /// reference preceding FROM items — so a comma-join with one is not a Cartesian product.
    TableFunction {
        name: Name,
        args: Vec<Expr>,
        alias: Option<Name>,
        /// `AS g (a, b)`: the names given to its output columns, in order.
        alias_columns: Vec<Name>,
        source_id: SourceId,
        /// Its output columns, normalized, in order: set by resolve where it can name them,
        /// `None` where they are unknown.
        columns: Option<Vec<String>>,
    },
}

/// Schema information bound to a base table during schema-aware resolve (F4).
/// `None` under structural resolve.
#[derive(Debug, Clone)]
pub struct SourceBinding {
    pub columns: Vec<(String, Type)>,
}

#[derive(Debug, Clone)]
pub struct ProjItem {
    pub expr: Expr,
    pub alias: Option<Name>,
}

/// GROUP BY keys. GROUPING SETS / ROLLUP / CUBE are not modeled in v0.1 and surface
/// as `Opaque` expressions in `keys`.
#[derive(Debug, Clone)]
pub struct Grouping {
    pub keys: Vec<Expr>,
    /// The source spelled `GROUP BY ALL`, and `keys` is its expansion. Recorded because the
    /// expansion is otherwise indistinguishable from an explicit `GROUP BY`, and no shipped
    /// engine accepts the `ALL` form — `group-by-all-unsupported` needs to say so.
    pub all: bool,
}

#[derive(Debug, Clone)]
pub struct OrderKey {
    pub expr: Expr,
    pub direction: Direction,
    pub nulls: NullsOrder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Asc,
    Desc,
    /// No explicit direction written.
    Default,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NullsOrder {
    First,
    Last,
    /// No explicit NULLS ordering written.
    Default,
}

/// `DISTINCT` / `DISTINCT ON (...)` / neither.
#[derive(Debug, Clone, Default)]
pub enum Distinct {
    #[default]
    No,
    All,
    On(Vec<Expr>),
}

/// A named window definition: `WINDOW w AS (PARTITION BY ...)`.
#[derive(Debug, Clone)]
pub struct NamedWindow {
    pub name: Name,
    pub spec: super::expr::WindowSpec,
}
