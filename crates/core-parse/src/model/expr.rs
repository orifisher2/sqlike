//! Scalar expressions — VARQ's own representation, not sqlparser's AST.
//!
//! Translate converts `ast::Expr` into this; anything VARQ doesn't model becomes
//! [`Expr::Opaque`] so analysis can decline rather than mis-read it.

use super::name::{Name, Span};
use super::stage::{OrderKey, Relation};
use super::ty::Type;

/// A stable identifier assigned to each FROM source during resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceId(pub u32);

/// A reference to a column. After resolution `binding` (and, with schema, `ty`) is set.
#[derive(Debug, Clone)]
pub struct ColumnRef {
    /// Table qualifier as written: `u` in `u.email`.
    pub qualifier: Option<Name>,
    pub name: Name,
    pub span: Span,
    /// Filled by resolve; what this reference binds to.
    pub binding: Option<Binding>,
    /// Filled by schema-aware resolve (F4); `None` under structural resolve.
    pub ty: Option<Type>,
}

/// What a [`ColumnRef`] resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Binding {
    /// A column provided by a FROM source (possibly in an enclosing scope —
    /// that is how correlated subqueries bind).
    Source { source: SourceId, column: String },
    /// An output column of the current stage, e.g. an ORDER BY referring to a
    /// SELECT-list alias.
    OutputAlias(String),
}

/// A literal value. Numbers keep their exact lexical form (precision-preserving,
/// `f64`-free, so the tree can derive equality/hash for v0.4 comparison later).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Literal {
    Number(String),
    Text(String),
    Bool(bool),
    Null,
    /// Typed literals: `DATE '2024-01-01'`, `INTERVAL '7 days'`, …
    Typed {
        ty: Type,
        raw: String,
    },
    /// An interval, canonicalized so two spellings of the same span compare equal. Months and days
    /// stay separate because they are not interconvertible: a month is 28-31 days depending on
    /// where it lands, which is exactly why `date + INTERVAL '1' MONTH` cannot be folded to a day
    /// count.
    Interval {
        months: i64,
        days: i64,
        micros: i64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinaryOp {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Plus,
    Minus,
    Multiply,
    Divide,
    Modulo,
    And,
    Or,
    Like,
    NotLike,
    ILike,
    Concat,
    /// An operator VARQ doesn't model individually; kept by symbol for display.
    Other(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnaryOp {
    Not,
    Minus,
    Plus,
    IsNull,
    IsNotNull,
}

/// The `OVER (...)` clause attached to a function call (makes it a window function).
#[derive(Debug, Clone)]
pub struct WindowSpec {
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderKey>,
    /// `ROWS`/`RANGE`/`GROUPS BETWEEN …`, or `None` when the query wrote no frame and the engine's
    /// default applies. Two absent frames match because the `ORDER BY` that decides the default is
    /// itself compared; an absent frame is **not** matched against an explicitly written one, even
    /// where the standard says they coincide — that would assert a default across six engines
    /// nobody has measured.
    pub frame: Option<WindowFrame>,
}

/// A window frame. `EXCLUDE` is absent because the parser rejects it outright, so a query carrying
/// one never reaches the model — it is a parse error, not a silently dropped clause.
#[derive(Debug, Clone)]
pub struct WindowFrame {
    pub units: FrameUnits,
    pub start: FrameBound,
    /// The shorthand `ROWS 1 PRECEDING` parses with no end bound and means `CURRENT ROW`, so it is
    /// normalized here — otherwise two spellings of one frame would compare unequal, which is the
    /// opposite of what modelling the frame is for.
    pub end: FrameBound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameUnits {
    Rows,
    Range,
    Groups,
}

/// `None` in `Preceding`/`Following` is `UNBOUNDED`.
#[derive(Debug, Clone)]
pub enum FrameBound {
    CurrentRow,
    Preceding(Option<Box<Expr>>),
    Following(Option<Box<Expr>>),
}

/// What a projection star carries beyond the `*` itself.
///
/// Reading a modified star as a bare one proved `SELECT * EXCLUDE (b)` equal to `SELECT *`, to a
/// star excluding a *different* column, and made two rewrites offer a fix that broke the query
/// (WM1, `docs/phase-wm1-wildcard-modifiers.md`). The three cases are kept apart because they want
/// different answers: expand, expand differently, or decline.
#[derive(Debug, Clone)]
pub enum WildcardModifiers {
    /// A bare `*` or `t.*`.
    None,
    /// DuckDB's `EXCLUDE (...)` and `REPLACE (expr AS name)`, modelled exactly: a valid query's
    /// names are always real columns of the star's sources, since the engine rejects any other
    /// (`Column "zz" in EXCLUDE list not found in FROM clause`, measured). Names match
    /// case-insensitively, also measured.
    Modelled {
        exclude: Vec<Name>,
        /// `(name, expr)`: the column `name` keeps its position and name, and takes `expr`'s value.
        replace: Vec<(Name, Expr)>,
    },
    /// `ILIKE`, `EXCEPT`, `RENAME` or a trailing alias on the star. No shipped dialect parses any
    /// of these today, so nothing reaches it; modelling them is not worth the guess, and the
    /// alternative to a guess is this.
    Unmodelled,
}

impl WildcardModifiers {
    /// Is this a bare star, which every pass may expand to the source's columns?
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

/// A scalar expression.
#[derive(Debug, Clone)]
pub enum Expr {
    Column(ColumnRef),
    Literal(Literal),
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
        /// Span of the whole unary expression, so a rewrite can splice it.
        span: Span,
    },
    /// A function or aggregate call. Whether it is an aggregate or a window function
    /// is derived from `name` + `over` (see [`Expr::is_aggregate`]), not baked in.
    Function {
        name: Name,
        args: Vec<Expr>,
        distinct: bool,
        over: Option<WindowSpec>,
        /// Span of the whole call (`fn(...)`), so a rewrite can splice it.
        span: Span,
        /// Aggregate or scalar on the query's engine. The translator does not know the engine and
        /// writes `Unknown`; the resolver sets it (`model::aggregates`).
        kind: FnKind,
    },
    Cast {
        expr: Box<Expr>,
        ty: Type,
        /// Span of the whole cast construct — lets a rewrite locate and splice it.
        span: Span,
    },
    Case {
        operand: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        else_branch: Option<Box<Expr>>,
        /// Span of the whole `CASE … END` — lets a rewrite locate and splice it.
        span: Span,
    },
    /// A row constructor — `(a, b)`. Modelled rather than left opaque so two spellings of the same
    /// tuple compare equal; the opaque form carried its aliases in the text and never matched.
    Tuple(Vec<Expr>),
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    /// `expr [NOT] BETWEEN low AND high` — an inclusive range test.
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
        /// Span of the whole `expr [NOT] BETWEEN low AND high` — used by the `reversed-between`
        /// rewrite to splice the swapped bounds.
        span: Span,
    },
    InSubquery {
        expr: Box<Expr>,
        subquery: Box<Relation>,
        negated: bool,
        /// Span of the whole `expr [NOT] IN (subquery)` — used by rewrites to splice.
        span: Span,
    },
    Exists {
        subquery: Box<Relation>,
        negated: bool,
    },
    /// A scalar subquery used as a value: `(SELECT ...)`. The span covers the construct,
    /// so rewrites can splice it (e.g. `count-star-vs-exists` → `EXISTS`).
    ScalarSubquery(Box<Relation>, Span),
    /// `*` or `t.*` in a projection; expanded during analysis when schema is known.
    Wildcard {
        qualifier: Option<Name>,
        span: Span,
        modifiers: WildcardModifiers,
    },
    /// A bind parameter — `$1`, `:name`, or `?` (the last is rewritten to a positional
    /// `$N` before parsing, since the Postgres grammar reads a bare `?` as the jsonb
    /// operator). Unlike [`Expr::Opaque`] this is *understood* — "a value binds here" —
    /// so analysis proceeds instead of declining. `ty` is filled by schema-aware resolve
    /// (P2); `None` under structural resolve.
    Placeholder {
        kind: PlaceholderKind,
        ty: Option<Type>,
        /// Source position of the marker, so a surface can highlight each bind slot.
        span: Span,
    },
    /// A construct VARQ does not model in v0.1. Carries the original SQL so analysis
    /// declines gracefully (transparent-reasoning principle).
    Opaque {
        sql: String,
        span: Option<Span>,
    },
}

/// The name of the trailing argument that carries one key of an aggregate's own `ORDER BY`
/// (`string_agg(x, ',' ORDER BY k)` is `string_agg(x, ',', "order by"(k, 'asc', 'nulls default'))`).
/// It contains a space, so no SQL call can be written with it.
pub const AGGREGATE_ORDER_KEY: &str = "order by";

/// The name `ARRAY[a, b]` is modelled under, as a call over its elements. It contains a space for
/// the same reason: `ARRAY(SELECT ..)` is a different value (no rows give an empty array there and
/// a one-element array of NULL in `ARRAY[(SELECT ..)]`), so the two must never share a name.
pub const ARRAY_CONSTRUCTOR: &str = "array of";

/// The names of `x OP ANY (array)` and `x OP ALL (array)`, written as calls of `x`, the array and
/// the operator: no SQL call can have them (they contain a space), and two that differ in the
/// operator, the quantifier or either operand are different calls. The subquery forms are written
/// out as `EXISTS` instead (`translate::quantified`).
pub const QUANTIFIED_ARRAY: [&str; 2] = ["any array", "all array"];

/// Whether a call carries its own `ORDER BY` (see [`AGGREGATE_ORDER_KEY`]).
pub fn has_own_order(args: &[Expr]) -> bool {
    args.iter().any(
        |a| matches!(a, Expr::Function { name, .. } if name.normalized() == AGGREGATE_ORDER_KEY),
    )
}

/// Which flavour of bind parameter a [`Expr::Placeholder`] is. A `?` is rewritten to a
/// fresh `$N` at parse time, so each `?` becomes a distinct `Positional` — which is exactly
/// the intended semantics (two `?`s are two parameters, one reused `$1` is one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceholderKind {
    /// `$1`, `$2`, … — the number is the parameter's identity.
    Positional(u32),
    /// `:name` / `$name` — the bare name, sigil stripped.
    Named(String),
}

/// Functions whose value can differ between evaluations within one statement (Postgres/MySQL/SQL
/// Server `VOLATILE`). `now()`/`current_date` are omitted — they are `STABLE` (fixed per statement),
/// so re-evaluating them is safe.
pub(crate) const VOLATILE_FNS: &[&str] = &[
    "random",
    "rand",
    "uuid",
    "gen_random_uuid",
    "uuid_generate_v1",
    "uuid_generate_v1mc",
    "uuid_generate_v4",
    "uuid_generate_v5",
    "sys_guid",
    "newid",
    "newsequentialid",
    "clock_timestamp",
    "timeofday",
    "nextval",
    "currval",
    "lastval",
    "setval",
];

/// Whether `e` is itself a call to a volatile function. Non-recursive, for callers with their
/// own walk that accept every other shape (unlike [`is_deterministic`]).
pub fn is_volatile_call(e: &Expr) -> bool {
    matches!(e, Expr::Function { name, .. } if VOLATILE_FNS.contains(&name.normalized().as_str()))
}

/// Whether `e` yields the same value on every evaluation (so two occurrences are interchangeable).
/// Every shape it accepts is volatile-free throughout; anything it cannot read is refused.
///
/// It is deliberately wider than `core`'s rule-side `expr_eq`, which compares neither `CAST` nor
/// `CASE`. That costs the rules nothing, because each of them pairs this test with `expr_eq` and a
/// shape `expr_eq` cannot compare never fires; the equalizer compares both shapes and needs them
/// (an `ORDER BY` on the alias of a `CAST` is the same ordering as one on the cast itself, and read
/// as volatile it was reported as a different one).
pub fn is_deterministic(e: &Expr) -> bool {
    match e {
        // `Wildcard` only occurs as `count(*)`'s argument.
        Expr::Column(_) | Expr::Literal(_) | Expr::Wildcard { .. } => true,
        Expr::Binary { left, right, .. } => is_deterministic(left) && is_deterministic(right),
        Expr::Unary { expr, .. } => is_deterministic(expr),
        Expr::Function {
            name,
            args,
            over: None,
            ..
        } => {
            !VOLATILE_FNS.contains(&name.normalized().as_str()) && args.iter().all(is_deterministic)
        }
        Expr::InList { expr, list, .. } => {
            is_deterministic(expr) && list.iter().all(is_deterministic)
        }
        Expr::Between {
            expr, low, high, ..
        } => is_deterministic(expr) && is_deterministic(low) && is_deterministic(high),
        Expr::Cast { expr, .. } => is_deterministic(expr),
        Expr::Case {
            operand,
            whens,
            else_branch,
            ..
        } => {
            operand
                .iter()
                .chain(else_branch)
                .all(|e| is_deterministic(e))
                && whens
                    .iter()
                    .all(|(w, t)| is_deterministic(w) && is_deterministic(t))
        }
        _ => false,
    }
}

/// What a function call is on the query's engine (`model::aggregates`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FnKind {
    Aggregate,
    Scalar,
    /// Not decided for an engine yet (the translator's), or a name the engine does not have.
    Unknown,
}

impl Expr {
    /// Whether this is an aggregate call *used as an aggregate* — a known aggregate
    /// name with no `OVER` clause. `SUM(x) OVER (...)` is a window function, not this.
    pub fn is_aggregate(&self) -> bool {
        match self {
            Expr::Function {
                name,
                over: None,
                kind,
                ..
            } => match kind {
                FnKind::Aggregate => true,
                FnKind::Scalar => false,
                FnKind::Unknown => super::aggregates::aggregate_somewhere(&name.normalized()),
            },
            _ => false,
        }
    }

    /// Whether this is a window function call (`... OVER (...)`).
    pub fn is_window(&self) -> bool {
        matches!(self, Expr::Function { over: Some(_), .. })
    }

    /// Whether anything at or after aggregation appears anywhere inside this expression.
    /// `GROUP BY ALL`'s implicit keys are the projection items where this is false, so a
    /// top-level [`Expr::is_aggregate`] test isn't enough: `count(*) + 1` is no more a
    /// grouping key than `count(*)` is. Window functions count too — they're evaluated after
    /// grouping, so one can never be a key.
    ///
    /// Deliberately does not descend into a subquery: an aggregate in there belongs to the
    /// inner query, not to this expression.
    pub fn contains_aggregate_or_window(&self) -> bool {
        if self.is_aggregate() || self.is_window() {
            return true;
        }
        match self {
            Expr::Binary { left, right, .. } => {
                left.contains_aggregate_or_window() || right.contains_aggregate_or_window()
            }
            Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => {
                expr.contains_aggregate_or_window()
            }
            Expr::Function { args, .. } | Expr::Tuple(args) => {
                args.iter().any(Expr::contains_aggregate_or_window)
            }
            Expr::Case {
                operand,
                whens,
                else_branch,
                ..
            } => {
                operand
                    .as_deref()
                    .is_some_and(Expr::contains_aggregate_or_window)
                    || whens.iter().any(|(w, t)| {
                        w.contains_aggregate_or_window() || t.contains_aggregate_or_window()
                    })
                    || else_branch
                        .as_deref()
                        .is_some_and(Expr::contains_aggregate_or_window)
            }
            Expr::InList { expr, list, .. } => {
                expr.contains_aggregate_or_window()
                    || list.iter().any(Expr::contains_aggregate_or_window)
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                expr.contains_aggregate_or_window()
                    || low.contains_aggregate_or_window()
                    || high.contains_aggregate_or_window()
            }
            Expr::InSubquery { expr, .. } => expr.contains_aggregate_or_window(),
            Expr::Column(_)
            | Expr::Literal(_)
            | Expr::Exists { .. }
            | Expr::ScalarSubquery(..)
            | Expr::Wildcard { .. }
            | Expr::Placeholder { .. }
            | Expr::Opaque { .. } => false,
        }
    }
}
