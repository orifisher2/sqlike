//! Translate: sqlparser AST → VARQ's stage model.
//!
//! Mechanical and (almost) one-to-one. Constructs VARQ doesn't model become
//! [`Expr::Opaque`] / [`Analyzed::Other`] so downstream analysis declines rather
//! than mis-reads. Source ids are placeholders here; [`super::resolve`] assigns them.

use crate::parser::{ast, Location};
use sqlparser::ast::Spanned;
use sqlparser::tokenizer::{Location as SqlLoc, Span as SqlSpan};

use super::dml::{Assignment, Delete, Insert, InsertSource, Update};
use super::expr::{
    is_deterministic, BinaryOp, ColumnRef, Expr, FnKind, FrameBound, FrameUnits, Literal,
    PlaceholderKind, SourceId, UnaryOp, WildcardModifiers, WindowFrame, WindowSpec,
    AGGREGATE_ORDER_KEY, ARRAY_CONSTRUCTOR, QUANTIFIED_ARRAY,
};
use super::name::{Name, Span, TableName};
use super::query::{Analyzed, Cte, Query};
use super::stage::{
    Direction, Distinct, From, Grouping, Join, JoinConstraint, JoinKind, NamedWindow, NullsOrder,
    OrderKey, ProjItem, Relation, RelationRef, SetOp, SetOpKind, SetQuantifier, Stage,
};
use super::ty::Type;

const PLACEHOLDER_SOURCE: SourceId = SourceId(0);

/// Cap on expression nesting depth. A flat operator chain (`a OR a OR …`, `a + a + …`) parses
/// with O(1) parser recursion — so sqlparser's own recursion limit never trips — but builds a
/// linearly-deep AST. Translating it (and every downstream tree walk) recurses to that depth and
/// overflows the stack, which aborts the whole process: a crash-the-server DoS on a few-KB input.
/// Past this depth we stop and mark the statement too complex (see [`translate`]). 256 is far
/// beyond any real query (expressions nest well under 50 deep) yet safely under the stack budget.
const MAX_EXPR_DEPTH: u32 = 256;

/// One query level's `WINDOW` definitions, by name.
type WindowDefs = Vec<(String, Option<WindowSpec>)>;

thread_local! {
    /// The `WINDOW` definitions in scope, one frame per query level, resolved to their specs
    /// (`None` where a definition cannot be resolved). A name is looked up in the innermost frame
    /// only: a subquery cannot use its outer query's window names.
    static WINDOWS: std::cell::RefCell<Vec<WindowDefs>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Puts a query level's `WINDOW` definitions in scope until dropped.
struct WindowScope;

impl WindowScope {
    fn of(sel: &ast::Select) -> Self {
        let mut defs: WindowDefs = Vec::new();
        for nw in &sel.named_window {
            let lookup = |n: &ast::Ident| window_in(&defs, n);
            let spec = match &nw.1 {
                ast::NamedWindowExpr::NamedWindow(base) => lookup(base),
                ast::NamedWindowExpr::WindowSpec(ws) => refine(ws, lookup),
            };
            defs.push((name_of(&nw.0).normalized(), spec));
        }
        Self::push(defs)
    }

    /// A query's `ORDER BY` sees no window names: DuckDB rejects `ORDER BY .. OVER w` (measured),
    /// and the empty frame keeps an enclosing query's `w` out of reach.
    fn none() -> Self {
        Self::push(Vec::new())
    }

    fn push(defs: WindowDefs) -> Self {
        WINDOWS.with(|w| w.borrow_mut().push(defs));
        WindowScope
    }
}

impl Drop for WindowScope {
    fn drop(&mut self) {
        WINDOWS.with(|w| w.borrow_mut().pop());
    }
}

fn window_in(defs: &[(String, Option<WindowSpec>)], name: &ast::Ident) -> Option<WindowSpec> {
    let name = name_of(name).normalized();
    defs.iter().rev().find(|(n, _)| *n == name)?.1.clone()
}

fn window_named(name: &ast::Ident) -> Option<WindowSpec> {
    WINDOWS.with(|w| window_in(w.borrow().last()?, name))
}

/// `(w ORDER BY ..)`, a window built on a named one, as the standard defines it: it takes `w`'s
/// `PARTITION BY`, and `w`'s `ORDER BY` unless it has its own, and its frame is its own. It may not
/// partition again, nor order a `w` that orders, nor copy a `w` with a frame (each an error on
/// Postgres), so those, and an unknown `w`, are `None`.
fn refine(
    ws: &ast::WindowSpec,
    lookup: impl Fn(&ast::Ident) -> Option<WindowSpec>,
) -> Option<WindowSpec> {
    let own = tr_window_spec(ws);
    let Some(base) = &ws.window_name else {
        return Some(own);
    };
    let base = lookup(base)?;
    let conflicts = !own.partition_by.is_empty()
        || base.frame.is_some()
        || (!base.order_by.is_empty() && !own.order_by.is_empty());
    (!conflicts).then_some(WindowSpec {
        partition_by: base.partition_by,
        order_by: if own.order_by.is_empty() {
            base.order_by
        } else {
            own.order_by
        },
        frame: own.frame,
    })
}

thread_local! {
    static EXPR_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static DEPTH_EXCEEDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Restores the recursion-depth counter on every exit path from [`tr_expr`].
struct DepthGuard;
impl Drop for DepthGuard {
    fn drop(&mut self) {
        EXPR_DEPTH.with(|d| d.set(d.get() - 1));
    }
}

/// Translate one parsed statement into the model.
pub fn translate(stmt: &ast::Statement) -> Analyzed {
    DEPTH_EXCEEDED.with(|f| f.set(false));
    let analyzed = match stmt {
        ast::Statement::Query(q) => Analyzed::Query(translate_query(q)),
        ast::Statement::Insert(i) => Analyzed::Insert(tr_insert(i)),
        ast::Statement::Update(u) => Analyzed::Update(Box::new(tr_update(u))),
        ast::Statement::Delete(d) => Analyzed::Delete(tr_delete(d)),
        other => Analyzed::Other {
            kind: statement_kind(other),
        },
    };
    // A statement whose expression nesting blew past the cap can't be walked safely.
    if DEPTH_EXCEEDED.with(|f| f.get()) {
        return Analyzed::TooComplex;
    }
    analyzed
}

fn statement_kind(stmt: &ast::Statement) -> String {
    // The leading keyword is a stable-enough label for "a statement we don't model".
    stmt.to_string()
        .split_whitespace()
        .next()
        .unwrap_or("UNKNOWN")
        .to_uppercase()
}

// --- queries / relations -------------------------------------------------------

fn translate_query(q: &ast::Query) -> Query {
    let ctes = q.with.as_ref().map(translate_ctes).unwrap_or_default();
    Query {
        ctes,
        body: tr_query_body(q),
    }
}

/// A query used as a relation (subquery, set-op branch, CTE body). Its own ORDER BY / LIMIT
/// are attached to the produced node, and an inner `WITH` is kept on the produced `Stage`
/// (a `WITH` on a set-op-bodied subquery has no single `Stage` to hold it and is dropped).
fn tr_query_as_relation(q: &ast::Query) -> Relation {
    let mut rel = tr_query_body(q);
    if let (Some(with), Relation::Stage(stage)) = (&q.with, &mut rel) {
        stage.ctes = translate_ctes(with);
    }
    rel
}

fn translate_ctes(with: &ast::With) -> Vec<Cte> {
    with.cte_tables
        .iter()
        .map(|cte| {
            let mut query = tr_query_as_relation(&cte.query);
            if !cte.alias.columns.is_empty() {
                apply_alias_columns(&mut query, &cte.alias.columns);
            }
            Cte {
                name: name_of(&cte.alias.name),
                query,
                recursive: with.recursive,
            }
        })
        .collect()
}

fn tr_query_body(q: &ast::Query) -> Relation {
    tr_query_body_at(q, 0)
}

fn tr_query_body_at(q: &ast::Query, depth: u32) -> Relation {
    let _windows = WindowScope::none();
    let mut rel = tr_relation(&q.body, depth);
    attach_order_limit(&mut rel, q);
    rel
}

/// Depth-capped for the same reason as [`tr_expr`] and `split_and`: a chain of set operations
/// (`SELECT … UNION ALL SELECT … UNION ALL …`) nests left as deeply as it is long, so translating
/// it — and every later walk, and the recursive `Drop` — descends to that depth. Within the old
/// 2 MiB `sql` cap this overflowed even the server's 64 MiB analysis stack and **aborted the
/// process**; within the current 512 KiB cap it survives but outruns the analysis timeout. Both are
/// the same unbounded structure, and it is the last one: conjuncts and joins are already capped.
fn tr_relation(body: &ast::SetExpr, depth: u32) -> Relation {
    if depth > MAX_EXPR_DEPTH {
        DEPTH_EXCEEDED.with(|f| f.set(true));
        return Relation::Stage(Box::default());
    }
    match body {
        ast::SetExpr::Select(sel) => {
            let _windows = WindowScope::of(sel);
            Relation::Stage(Box::new(tr_select(sel)))
        }
        ast::SetExpr::Query(inner) => tr_query_body_at(inner, depth + 1),
        // `BY NAME` matches the branches by column name and not by position, and on DuckDB it
        // unions the two **sets** of names, filling a branch's missing column with NULL: measured,
        // `SELECT x, y FROM t UNION ALL BY NAME SELECT y, z FROM u` returns three columns, which is
        // neither branch's arity. Read as positional it is a different query, and the equalizer
        // proved a by-name union equal to a positional one. Declining is the only sound reading the
        // model has; translating it would need both branches' resolved columns and a NULL fill,
        // which is a feature rather than a correctness fix.
        ast::SetExpr::SetOperation {
            set_quantifier:
                ast::SetQuantifier::ByName
                | ast::SetQuantifier::AllByName
                | ast::SetQuantifier::DistinctByName,
            ..
        } => Relation::Stage(Box::new(opaque_stage(&body.to_string()))),
        ast::SetExpr::SetOperation {
            left,
            op,
            set_quantifier,
            right,
        } => Relation::SetOp(Box::new(SetOp {
            limit_with_ties: false,
            op: match op {
                ast::SetOperator::Union => SetOpKind::Union,
                ast::SetOperator::Intersect => SetOpKind::Intersect,
                ast::SetOperator::Except | ast::SetOperator::Minus => SetOpKind::Except,
            },
            // The `ByName` spellings are declined above, so what reaches here is positional.
            quantifier: match set_quantifier {
                ast::SetQuantifier::All => SetQuantifier::All,
                _ => SetQuantifier::Distinct,
            },
            left: tr_relation(left, depth + 1),
            right: tr_relation(right, depth + 1),
            ordering: Vec::new(),
            ordering_all: false,
            ordering_span: None,
            limit: None,
            offset: None,
        })),
        // `VALUES (a, b), (c, d)` is a literal table — model it as its SQL-equivalent
        // `SELECT a, b UNION ALL SELECT c, d`, reusing the set-op machinery.
        ast::SetExpr::Values(v) if !v.rows.is_empty() => tr_values(v),
        // TABLE / embedded DML as a query body: not modeled structurally.
        other => Relation::Stage(Box::new(opaque_stage(&other.to_string()))),
    }
}

/// `VALUES (r1), (r2), …` → `SELECT r1 UNION ALL SELECT r2 UNION ALL …`, one single-row stage per
/// row, folded left-deep. Columns are named `EXPR$0, EXPR$1, …` (the generator convention these
/// benchmarks use); an explicit `AS t(a, b)` alias overrides them in [`tr_table_factor`].
///
/// That chain is as deep as the list is long, so its rows are capped like the arms of a written
/// one ([`tr_relation`]): uncapped, 512 KiB of rows took minutes on both endpoints.
fn tr_values(v: &ast::Values) -> Relation {
    if v.rows.len() > MAX_EXPR_DEPTH as usize {
        DEPTH_EXCEEDED.with(|f| f.set(true));
        return Relation::Stage(Box::default());
    }
    let row_stage = |row: &ast::Parens<Vec<ast::Expr>>| {
        let projection = row
            .content
            .iter()
            .enumerate()
            .map(|(i, e)| ProjItem {
                expr: tr_expr(e),
                alias: Some(Name::new(format!("EXPR${i}"), false)),
            })
            .collect();
        Relation::Stage(Box::new(Stage {
            projection,
            ..Stage::default()
        }))
    };
    let mut it = v.rows.iter();
    let first = row_stage(it.next().expect("non-empty rows checked by caller"));
    it.fold(first, |left, row| {
        Relation::SetOp(Box::new(SetOp {
            limit_with_ties: false,
            op: SetOpKind::Union,
            quantifier: SetQuantifier::All,
            left,
            right: row_stage(row),
            ordering: Vec::new(),
            ordering_all: false,
            ordering_span: None,
            limit: None,
            offset: None,
        }))
    })
}

/// Apply a derived table's explicit column aliases (`… AS t(a, b)`) by renaming the output columns.
/// A set op takes its output names from the first branch, but every branch is renamed so a
/// multi-row `VALUES` exposes consistent column names on each row (needed once branches are compared
/// or distributed individually).
fn apply_alias_columns(rel: &mut Relation, cols: &[ast::TableAliasColumnDef]) {
    let names: Vec<Name> = cols.iter().map(|c| name_of(&c.name)).collect();
    rename_columns(rel, &names);
}

/// Name a relation's output columns positionally, as a derived table's or CTE's column list does
/// (`(SELECT a, b FROM t) AS d (x, y)`, `WITH c (x, y) AS (...)`).
pub fn rename_columns(rel: &mut Relation, names: &[Name]) {
    match rel {
        Relation::Stage(s) => {
            for (p, n) in s.projection.iter_mut().zip(names) {
                p.alias = Some(n.clone());
            }
        }
        Relation::SetOp(op) => {
            rename_columns(&mut op.left, names);
            rename_columns(&mut op.right, names);
        }
    }
}

fn opaque_stage(sql: &str) -> Stage {
    Stage {
        projection: vec![ProjItem {
            expr: Expr::Opaque {
                sql: sql.to_string(),
                span: None,
            },
            alias: None,
        }],
        ..Stage::default()
    }
}

fn tr_select(sel: &ast::Select) -> Stage {
    let mut filter = Vec::new();
    if let Some(sel_expr) = &sel.selection {
        split_and(sel_expr, &mut filter, 0);
    }
    let mut having = Vec::new();
    if let Some(h) = &sel.having {
        split_and(h, &mut having, 0);
    }
    let mut qualify = Vec::new();
    if let Some(q) = &sel.qualify {
        split_and(q, &mut qualify, 0);
    }
    // DuckDB's `FROM t` with no `SELECT` is `SELECT * FROM t`. Dropping the flavor left the
    // projection **empty**, which is the absence of the information rather than "no columns": the
    // comparator read `FROM t` and `SELECT * FROM t` as different queries, and `select-star` never
    // fired on a form that is a star by definition (FD1). An exact mapping, so not a decline.
    let projection: Vec<ProjItem> = match sel.flavor {
        ast::SelectFlavor::FromFirstNoSelect => vec![ProjItem {
            expr: Expr::Wildcard {
                qualifier: None,
                span: zero_span(),
                modifiers: WildcardModifiers::None,
            },
            alias: None,
        }],
        _ => sel.projection.iter().map(tr_select_item).collect(),
    };
    // A semi or anti join in the FROM becomes an `EXISTS` conjunct here (SA2), so the FROM hands
    // back both halves.
    let (from, semi_conjuncts) = tr_from(&sel.from);
    filter.extend(semi_conjuncts);
    Stage {
        ctes: Vec::new(),
        from,
        filter,
        grouping: tr_group_by(&sel.group_by, &projection),
        grouping_span: tr_group_by_span(&sel.group_by),
        having,
        having_span: sel.having.as_ref().map(|h| conv_span(h.span())),
        qualify,
        windows: tr_named_windows(&sel.named_window),
        projection,
        distinct: match &sel.distinct {
            None | Some(ast::Distinct::All) => Distinct::No,
            Some(ast::Distinct::Distinct) => Distinct::All,
            Some(ast::Distinct::On(exprs)) => Distinct::On(exprs.iter().map(tr_expr).collect()),
        },
        ordering: Vec::new(),
        ordering_all: false,
        ordering_span: None,
        // `SELECT TOP n` (T-SQL) is a row limit like `LIMIT`; model it so the limit-aware rules
        // see it. The outer query's `LIMIT`/`FETCH` (if any) takes precedence in attach_order_limit.
        limit: tr_top(sel.top.as_ref()),
        limit_with_ties: sel.top.as_ref().is_some_and(|t| t.with_ties),
        limit_span: None,
        offset: None,
    }
}

/// `TOP n` / `TOP (expr)` (SQL Server) as a limit expression.
///
/// `TOP n PERCENT` is **not** a row count, and reading its `n` as one proved `TOP 10 PERCENT` equal
/// to `TOP 10`, which return 5 and 10 rows on a 50-row table (FD1, measured on SQL Server 2022).
/// It becomes `Opaque` rather than a number plus a flag, because a flag leaves the trap in place:
/// every pass that reads the limit as a count would have to remember to check it, while nothing can
/// misread an `Opaque`.
fn tr_top(top: Option<&ast::Top>) -> Option<Expr> {
    let top = top?;
    let quantity = top.quantity.as_ref()?;
    if top.percent {
        let n = match quantity {
            ast::TopQuantity::Expr(e) => e.to_string(),
            ast::TopQuantity::Constant(n) => n.to_string(),
        };
        return Some(Expr::Opaque {
            sql: format!("{n} PERCENT"),
            span: None,
        });
    }
    match quantity {
        ast::TopQuantity::Expr(e) => Some(tr_expr(e)),
        ast::TopQuantity::Constant(n) => Some(Expr::Literal(Literal::Number(n.to_string()))),
    }
}

fn attach_order_limit(rel: &mut Relation, q: &ast::Query) {
    let ordering_all = matches!(
        &q.order_by,
        Some(ast::OrderBy {
            kind: ast::OrderByKind::All(_),
            ..
        })
    );
    let (ordering, ordering_span) = match &q.order_by {
        Some(ast::OrderBy {
            kind: ast::OrderByKind::Expressions(exprs),
            ..
        }) => {
            let span = exprs.first().zip(exprs.last()).map(|(f, l)| {
                Span::new(conv_loc(f.expr.span().start), conv_loc(l.expr.span().end))
            });
            (exprs.iter().map(tr_order_key).collect(), span)
        }
        // `ORDER BY ALL` has no key expressions to translate, so the span stays `None`.
        Some(ast::OrderBy {
            kind: ast::OrderByKind::All(options),
            ..
        }) => (order_by_all_keys(rel, options), None),
        None => (Vec::new(), None),
    };
    let (limit, offset) = match &q.limit_clause {
        Some(ast::LimitClause::LimitOffset { limit, offset, .. }) => (
            limit.as_ref().map(tr_expr),
            offset.as_ref().map(|o| tr_expr(&o.value)),
        ),
        Some(ast::LimitClause::OffsetCommaLimit { offset, limit }) => {
            (Some(tr_expr(limit)), Some(tr_expr(offset)))
        }
        None => (None, None),
    };
    // Span of the plain `LIMIT n` count, for the exists-with-limit clause-drop rewrite. Only the
    // standard form carries a `LIMIT` keyword to scan back to; `TOP`/`FETCH`/`m, n` stay `None`.
    let limit_span = match &q.limit_clause {
        Some(ast::LimitClause::LimitOffset { limit: Some(l), .. }) => Some(conv_span(l.span())),
        _ => None,
    };
    // `OFFSET … FETCH NEXT n ROWS ONLY` (T-SQL / standard) is a row limit too — its OFFSET lands
    // in `limit_clause` above, but the count is in `q.fetch`. Fall back to it when there's no LIMIT.
    let limit = limit.or_else(|| {
        q.fetch
            .as_ref()
            .and_then(|f| f.quantity.as_ref())
            .map(tr_expr)
    });
    match rel {
        // `.or(s.limit.take())` keeps a `SELECT TOP n` already set by tr_select when the outer
        // query has no LIMIT/FETCH (they can't both apply to one select).
        Relation::Stage(s) => {
            s.ordering = ordering;
            s.ordering_all = ordering_all;
            s.ordering_span = ordering_span;
            // The flag belongs to whichever limit wins: an outer LIMIT/FETCH replaces a TOP, ties
            // and all, and without one the TOP keeps its own WITH TIES.
            if limit.is_some() {
                s.limit_with_ties = q.fetch.as_ref().is_some_and(|f| f.with_ties);
            }
            s.limit = limit.or(s.limit.take());
            s.limit_span = limit_span;
            s.offset = offset;
        }
        Relation::SetOp(so) => {
            so.ordering = ordering;
            so.ordering_all = ordering_all;
            so.ordering_span = ordering_span;
            so.limit_with_ties = q.fetch.as_ref().is_some_and(|f| f.with_ties);
            so.limit = limit;
            so.offset = offset;
        }
    }
}

/// `ORDER BY ALL` (DuckDB) as one key per output column, which is what the clause means: DuckDB
/// documents it as `ORDER BY 1, 2, ... n`. Expanding it here is the same move `tr_group_by` makes
/// for `GROUP BY ALL`, and for the same reason: left in the catch-all it entered the model as an
/// *empty* ordering, so `limit-without-order-by` fired on a query that is ordered and the equalizer
/// proved `ORDER BY ALL ... LIMIT 5` equal to the unordered form, which returns different rows.
///
/// The NULL position is not the one `resolve_nulls` would pick, and the difference is measured, not
/// read off a manual (`varq-verify::duckdb_order_by_all`). `ORDER BY ALL DESC` is the exact reverse
/// of `ORDER BY ALL`, so it sorts NULLs **first**, while a written `ORDER BY a DESC` on DuckDB sorts
/// them last. An explicit `NULLS FIRST`/`NULLS LAST` on the clause is ignored by the engine, so it
/// is ignored here too; the verification test asserts that, so a DuckDB that starts honouring it
/// fails there instead of silently making two different orderings compare equal.
fn order_by_all_keys(rel: &Relation, options: &ast::OrderByOptions) -> Vec<OrderKey> {
    let direction = match options.asc {
        Some(true) => Direction::Asc,
        Some(false) => Direction::Desc,
        None => Direction::Default,
    };
    let nulls = match direction {
        Direction::Desc => NullsOrder::First,
        Direction::Asc | Direction::Default => NullsOrder::Last,
    };
    output_projection(rel)
        .iter()
        .map(|p| OrderKey {
            expr: p.expr.clone(),
            direction,
            nulls,
        })
        .collect()
}

/// The projection whose columns a set-op's output carries, which is the leftmost branch's: a set
/// operation takes its column names and positions from its first operand.
fn output_projection(rel: &Relation) -> &[ProjItem] {
    match rel {
        Relation::Stage(s) => &s.projection,
        Relation::SetOp(so) => output_projection(&so.left),
    }
}

/// Keys are capped like conjuncts: a rule or a normalizer pass that pairs them is quadratic in
/// their number, and 512 KiB of keys held one rule for minutes.
fn tr_group_by(g: &ast::GroupByExpr, projection: &[ProjItem]) -> Option<Grouping> {
    let grouping = tr_group_keys(g, projection)?;
    if grouping.keys.len() > MAX_EXPR_DEPTH as usize {
        DEPTH_EXCEEDED.with(|f| f.set(true));
    }
    Some(grouping)
}

fn tr_group_keys(g: &ast::GroupByExpr, projection: &[ProjItem]) -> Option<Grouping> {
    match g {
        ast::GroupByExpr::Expressions(exprs, _) if !exprs.is_empty() => Some(Grouping {
            keys: exprs.iter().map(tr_expr).collect(),
            all: false,
        }),
        // `GROUP BY ALL` groups by every projection item not computed at or after aggregation.
        // Expanding it here is what stops the grouping rules reading the query as ungrouped;
        // leaving `None` made them fire on a query the user wrote correctly. An empty key list
        // (`SELECT count(*) … GROUP BY ALL`) is the right answer, and distinct from `None`.
        //
        // Provisional against a real engine: no shipped dialect accepts `ALL`, so DD3c is the
        // first chance to measure this against DuckDB. The rule is DuckDB's documented one.
        ast::GroupByExpr::All(_) => Some(Grouping {
            keys: projection
                .iter()
                .map(|p| p.expr.clone())
                .filter(|e| !e.contains_aggregate_or_window())
                .collect(),
            all: true,
        }),
        _ => None,
    }
}

/// Span of the `GROUP BY` keys (first key start … last key end), mirroring `ordering_span`.
fn tr_group_by_span(g: &ast::GroupByExpr) -> Option<Span> {
    let ast::GroupByExpr::Expressions(exprs, _) = g else {
        return None;
    };
    exprs
        .first()
        .zip(exprs.last())
        .map(|(f, l)| Span::new(conv_loc(f.span().start), conv_loc(l.span().end)))
}

fn tr_named_windows(windows: &[ast::NamedWindowDefinition]) -> Vec<NamedWindow> {
    windows
        .iter()
        .filter_map(|nw| match &nw.1 {
            ast::NamedWindowExpr::WindowSpec(ws) => Some(NamedWindow {
                name: name_of(&nw.0),
                spec: tr_window_spec(ws),
            }),
            ast::NamedWindowExpr::NamedWindow(_) => None,
        })
        .collect()
}

fn tr_select_item(item: &ast::SelectItem) -> ProjItem {
    match item {
        ast::SelectItem::UnnamedExpr(e) => ProjItem {
            expr: tr_expr(e),
            alias: None,
        },
        ast::SelectItem::ExprWithAlias { expr, alias } => ProjItem {
            expr: tr_expr(expr),
            alias: Some(name_of(alias)),
        },
        ast::SelectItem::ExprWithAliases { expr, aliases } => ProjItem {
            expr: tr_expr(expr),
            alias: aliases.first().map(name_of),
        },
        ast::SelectItem::QualifiedWildcard(kind, opts) => ProjItem {
            expr: Expr::Wildcard {
                qualifier: qualified_wildcard_name(kind),
                span: conv_span(opts.wildcard_token.0.span),
                modifiers: tr_wildcard_modifiers(opts),
            },
            alias: None,
        },
        ast::SelectItem::Wildcard(opts) => ProjItem {
            expr: Expr::Wildcard {
                qualifier: None,
                span: conv_span(opts.wildcard_token.0.span),
                modifiers: tr_wildcard_modifiers(opts),
            },
            alias: None,
        },
    }
}

/// What the star carries beyond the `*` itself.
///
/// Destructured field by field on purpose. A `..` here is how the modifiers came to be dropped in
/// the first place, and it would let a seventh option join `WildcardAdditionalOptions` without
/// anyone noticing. This way the compiler asks.
fn tr_wildcard_modifiers(opts: &ast::WildcardAdditionalOptions) -> WildcardModifiers {
    let ast::WildcardAdditionalOptions {
        wildcard_token: _,
        opt_ilike,
        opt_exclude,
        opt_except,
        opt_replace,
        opt_rename,
        opt_alias,
    } = opts;
    if opt_ilike.is_some() || opt_except.is_some() || opt_rename.is_some() || opt_alias.is_some() {
        return WildcardModifiers::Unmodelled;
    }
    let exclude = match opt_exclude {
        Some(ast::ExcludeSelectItem::Single(name)) => vec![object_name_last(name)],
        Some(ast::ExcludeSelectItem::Multiple(names)) => {
            names.iter().map(object_name_last).collect()
        }
        None => Vec::new(),
    };
    let replace: Vec<(Name, Expr)> = opt_replace
        .iter()
        .flat_map(|r| &r.items)
        .map(|item| (name_of(&item.column_name), tr_expr(&item.expr)))
        .collect();
    if exclude.is_empty() && replace.is_empty() {
        return WildcardModifiers::None;
    }
    WildcardModifiers::Modelled { exclude, replace }
}

fn qualified_wildcard_name(kind: &ast::SelectItemQualifiedWildcardKind) -> Option<Name> {
    match kind {
        ast::SelectItemQualifiedWildcardKind::ObjectName(name) => Some(object_name_last(name)),
        ast::SelectItemQualifiedWildcardKind::Expr(_) => None,
    }
}

// --- FROM / joins --------------------------------------------------------------

fn tr_from(tables: &[ast::TableWithJoins]) -> (Option<From>, Vec<Expr>) {
    // Joins nest left, so this count is also the depth every later walk — and the recursive `Drop`
    // — descends to, exactly like an expression chain. It is capped for the same reason, plus one
    // more: a rule that examines each join against its stage is quadratic in this count, which cost
    // 2.1 s of the 3.5 s spent on a 128 KB join chain. Real SQL is orders of magnitude below the
    // cap; engines themselves stop exhaustively planning joins in the single digits.
    let joins =
        tables.iter().map(|t| t.joins.len()).sum::<usize>() + tables.len().saturating_sub(1);
    if joins > MAX_EXPR_DEPTH as usize {
        DEPTH_EXCEEDED.with(|f| f.set(true));
        return (None, Vec::new());
    }
    let mut iter = tables.iter();
    let Some(first) = iter.next() else {
        return (None, Vec::new());
    };
    let (mut acc, mut conjuncts) = tr_table_with_joins(first);
    // Comma-separated FROM items are cross joins.
    for twj in iter {
        let (right, more) = tr_table_with_joins(twj);
        conjuncts.extend(more);
        acc = From::Join(Box::new(Join {
            left: acc,
            right,
            kind: JoinKind::Cross,
            constraint: JoinConstraint::None,
            span: conv_span(twj.span()),
        }));
    }
    (Some(acc), conjuncts)
}

/// One FROM item with its joins, plus the filter conjuncts a semi or anti join contributes.
///
/// `a LEFT SEMI JOIN b ON p` is `FROM a WHERE EXISTS (SELECT 1 FROM b WHERE p)`, and the anti form
/// is the same with `NOT EXISTS`. The translation is **total** rather than best-effort, which is
/// what separates it from the inner-join reading #988 removed: a semi join projects only its left
/// side, so the right side is a test and nothing else, and there is nothing to lose. The
/// normalizer's canonical form for a semijoin is already `EXISTS`, so this hands it the shape it
/// converges rather than a join kind the model does not have (SA2).
fn tr_table_with_joins(twj: &ast::TableWithJoins) -> (From, Vec<Expr>) {
    // A join whose row semantics `JoinKind` cannot carry makes the whole FROM opaque, so every
    // consumer declines instead of reading it as something else. Read as inner, a semi join
    // duplicates the left rows it exists to deduplicate, and an anti join returns exactly the rows
    // it exists to exclude: the equalizer proved both equal to a plain inner join, on a public
    // endpoint, and the second pair are complements.
    if twj
        .joins
        .iter()
        .any(|j| is_unmodelled_join(&j.join_operator))
    {
        return (opaque_from(&twj.to_string()), Vec::new());
    }
    let mut acc = tr_table_factor(&twj.relation);
    let mut conjuncts = Vec::new();
    for join in &twj.joins {
        if let Some(negated) = semi_or_anti(&join.join_operator) {
            conjuncts.push(Expr::Exists {
                subquery: Box::new(Relation::Stage(Box::new(Stage {
                    projection: vec![ProjItem {
                        expr: Expr::Literal(Literal::Number("1".into())),
                        alias: None,
                    }],
                    from: Some(tr_table_factor(&join.relation)),
                    filter: semi_join_condition(&join.join_operator),
                    ..Stage::default()
                }))),
                negated,
            });
            continue;
        }
        let (kind, constraint) = tr_join_operator(&join.join_operator);
        let mut right = tr_table_factor(&join.relation);
        // An APPLY's right side sees the tables to its left without the word LATERAL: SQL Server
        // runs `FROM t CROSS APPLY (SELECT .. WHERE u.id = t.id) AS x`, and read as a plain derived
        // table `t` was out of scope there and `check` reported it as an unknown alias.
        if matches!(
            join.join_operator,
            ast::JoinOperator::CrossApply | ast::JoinOperator::OuterApply
        ) {
            if let From::Relation(RelationRef::Derived { lateral, .. }) = &mut right {
                *lateral = true;
            }
        }
        acc = From::Join(Box::new(Join {
            left: acc,
            right,
            kind,
            constraint,
            span: conv_span(join.span()),
        }));
    }
    (acc, conjuncts)
}

/// A FROM the model declines to read, kept as text so every consumer refuses rather than guesses.
fn opaque_from(sql: &str) -> From {
    From::Relation(RelationRef::Derived {
        subquery: Box::new(Relation::Stage(Box::new(opaque_stage(sql)))),
        alias: Name::new("_unmodelled_join", false),
        lateral: false,
        source_id: PLACEHOLDER_SOURCE,
    })
}

/// `Some(negated)` when this join is a left-handed semi or anti join, which becomes an `EXISTS` or
/// `NOT EXISTS` over its right side.
///
/// A bare `SEMI JOIN` / `ANTI JOIN` is the left form under another name in the dialects that spell
/// it that way, and it reaches the parser as its own variant rather than the `Left*` one, so both
/// are listed. The **right**-handed forms swap which side survives, which is a different rewrite,
/// and they stay with `is_unmodelled_join` until something needs them.
fn semi_or_anti(op: &ast::JoinOperator) -> Option<bool> {
    use ast::JoinOperator as J;
    match op {
        J::Semi(c) | J::LeftSemi(c) => semi_join_readable(c).then_some(false),
        J::Anti(c) | J::LeftAnti(c) => semi_join_readable(c).then_some(true),
        _ => None,
    }
}

/// Whether the join condition is one the `EXISTS` form can carry. `ON p` becomes the subquery's
/// filter and no condition at all becomes an unfiltered `EXISTS`, which is the right reading of a
/// semi join with no predicate. `USING` and `NATURAL` need both sides' resolved column lists to
/// expand, which translation does not have, so they are left to decline.
fn semi_join_readable(c: &ast::JoinConstraint) -> bool {
    matches!(c, ast::JoinConstraint::On(_) | ast::JoinConstraint::None)
}

fn semi_join_condition(op: &ast::JoinOperator) -> Vec<Expr> {
    use ast::JoinOperator as J;
    let (J::Semi(c) | J::LeftSemi(c) | J::Anti(c) | J::LeftAnti(c)) = op else {
        return Vec::new();
    };
    let ast::JoinConstraint::On(e) = c else {
        return Vec::new();
    };
    let mut out = Vec::new();
    split_and(e, &mut out, 0);
    out
}

fn tr_join_operator(op: &ast::JoinOperator) -> (JoinKind, JoinConstraint) {
    use ast::JoinOperator as J;
    match op {
        J::Inner(c) | J::Join(c) => (JoinKind::Inner, tr_constraint(c)),
        J::Left(c) | J::LeftOuter(c) => (JoinKind::Left, tr_constraint(c)),
        J::Right(c) | J::RightOuter(c) => (JoinKind::Right, tr_constraint(c)),
        J::FullOuter(c) => (JoinKind::Full, tr_constraint(c)),
        J::CrossJoin(_) => (JoinKind::Cross, JoinConstraint::None),
        // `OUTER APPLY` is `LEFT JOIN LATERAL … ON true`: it keeps the outer row when the right
        // side yields nothing, which is the whole difference from `CROSS APPLY`. Read as an inner
        // join it lost that, and the equalizer proved the two equal. Measured on SQL Server 2022
        // with an empty right table: `a CROSS APPLY b` returns 0 rows, `a OUTER APPLY b` returns 2.
        J::OuterApply => (
            JoinKind::Left,
            JoinConstraint::On(Expr::Literal(Literal::Bool(true)), zero_span()),
        ),
        // What is left: an inner join wearing a different name. `STRAIGHT_JOIN` is MySQL's inner
        // join with a join-order hint, and `CROSS APPLY` is SQL Server's inner join with a
        // correlated right side, which is the form this product's own LATERAL rewrites suggest.
        other => (JoinKind::Inner, join_operator_constraint(other)),
    }
}

fn join_operator_constraint(op: &ast::JoinOperator) -> JoinConstraint {
    match op {
        ast::JoinOperator::StraightJoin(c) => tr_constraint(c),
        _ => JoinConstraint::None,
    }
}

/// A join operator the stage model has no [`JoinKind`] for, so the only sound reading is none.
///
/// Deliberately only the semi and anti joins. `OUTER APPLY` and `ASOF` are arguably the same case
/// (the inner reading drops the outer-ness and the match condition), but nothing in the suites or
/// the corpora exercises either, so they stay as they were pending a decision rather than changing
/// behaviour nobody asked about.
fn is_unmodelled_join(op: &ast::JoinOperator) -> bool {
    use ast::JoinOperator as J;
    match op {
        // The right-handed forms keep the *right* side and test the left, which is a different
        // rewrite from the one `semi_or_anti` performs, so they still decline.
        J::RightSemi(_) | J::RightAnti(_) => true,
        // An as-of join takes the nearest row satisfying an inequality, one per key, which no
        // `JoinKind` expresses. It was previously left reading as an inner join and was safe only
        // because the DuckDB spelling did not parse; PG1g makes it parse, so it has to decline in
        // the same change or `a ASOF JOIN b` would be proved equal to `a JOIN b`.
        J::AsOf { .. } => true,
        // A left-handed one declines only when its condition is a shape the `EXISTS` form cannot
        // carry; otherwise `semi_or_anti` has already taken it.
        J::Semi(c) | J::LeftSemi(c) | J::Anti(c) | J::LeftAnti(c) => !semi_join_readable(c),
        _ => false,
    }
}

fn tr_constraint(c: &ast::JoinConstraint) -> JoinConstraint {
    match c {
        ast::JoinConstraint::On(e) => JoinConstraint::On(tr_expr(e), conv_span(e.span())),
        ast::JoinConstraint::Using(names) => {
            JoinConstraint::Using(names.iter().map(object_name_last).collect())
        }
        ast::JoinConstraint::Natural => JoinConstraint::Natural,
        ast::JoinConstraint::None => JoinConstraint::None,
    }
}

fn alias_columns(alias: Option<&ast::TableAlias>) -> Vec<Name> {
    alias
        .iter()
        .flat_map(|a| a.columns.iter().map(|c| name_of(&c.name)))
        .collect()
}

/// `WITH ORDINALITY` (or BigQuery's `WITH OFFSET`) adds a column the model does not carry, so such
/// a call is named apart, with a space no SQL function name has, and never meets the plain call.
fn table_function(
    name: Name,
    args: Vec<Expr>,
    alias: Option<&ast::TableAlias>,
    numbered: bool,
) -> From {
    let name = if numbered {
        Name::new(format!("{} with ordinality", name.normalized()), false)
    } else {
        name
    };
    From::Relation(RelationRef::TableFunction {
        name,
        args,
        alias: alias.map(|a| name_of(&a.name)),
        alias_columns: alias_columns(alias),
        source_id: PLACEHOLDER_SOURCE,
        columns: None,
    })
}

fn tr_table_factor(tf: &ast::TableFactor) -> From {
    match tf {
        // `name(args) AS a` is a table-valued function; a bare `name` is a base table.
        ast::TableFactor::Table {
            name,
            alias,
            args: Some(targs),
            with_ordinality,
            ..
        } => table_function(
            object_name_last(name),
            targs.args.iter().map(tr_function_arg).collect(),
            alias.as_ref(),
            *with_ordinality,
        ),
        ast::TableFactor::Table { name, alias, .. } => From::Relation(RelationRef::BaseTable {
            name: object_name_to_table(name),
            alias: alias.as_ref().map(|a| name_of(&a.name)),
            alias_columns: alias_columns(alias.as_ref()),
            span: object_name_span(name),
            source_id: PLACEHOLDER_SOURCE,
            binding: None,
        }),
        ast::TableFactor::Function {
            name,
            args,
            alias,
            with_ordinality,
            ..
        } => table_function(
            object_name_last(name),
            args.iter().map(tr_function_arg).collect(),
            alias.as_ref(),
            *with_ordinality,
        ),
        ast::TableFactor::UNNEST {
            array_exprs,
            alias,
            with_offset,
            with_ordinality,
            ..
        } => table_function(
            Name::new("unnest", false),
            array_exprs.iter().map(tr_expr).collect(),
            alias.as_ref(),
            *with_ordinality || *with_offset,
        ),
        ast::TableFactor::Derived {
            lateral,
            subquery,
            alias,
            ..
        } => {
            let mut subrel = tr_query_as_relation(subquery);
            if let Some(a) = alias {
                if !a.columns.is_empty() {
                    apply_alias_columns(&mut subrel, &a.columns);
                }
            }
            From::Relation(RelationRef::Derived {
                subquery: Box::new(subrel),
                alias: alias
                    .as_ref()
                    .map(|a| name_of(&a.name))
                    .unwrap_or_else(|| Name::new("_derived", false)),
                lateral: *lateral,
                source_id: PLACEHOLDER_SOURCE,
            })
        }
        ast::TableFactor::NestedJoin {
            table_with_joins,
            alias,
        } => match tr_table_with_joins(table_with_joins) {
            // VR2. An alias on a parenthesised join means three things across the engines: Postgres
            // and DuckDB hide the inner names behind it, SQLite adds it beside them, and MySQL,
            // MariaDB and SQL Server refuse it. Dropping it let `t.x` resolve where five engines
            // fail, which proved such a query equal to its unaliased form.
            _ if alias.is_some() => opaque_from(&table_with_joins.to_string()),
            (from, conjuncts) if conjuncts.is_empty() => from,
            // A semi join inside a parenthesised join would have its `EXISTS` hoisted to the
            // enclosing stage's WHERE, which is only sound when nothing above null-extends it. A
            // nested join can sit on the right of a LEFT JOIN, where the filter would then apply
            // after the NULL-extension and drop rows the join kept. Declined rather than reasoned
            // about per position.
            _ => opaque_from(&table_with_joins.to_string()),
        },
        // Table functions, UNNEST, PIVOT, etc.: not modeled; keep the text as a name.
        other => From::Relation(RelationRef::BaseTable {
            name: TableName {
                schema: None,
                name: Name::new(other.to_string(), false),
            },
            alias: None,
            alias_columns: Vec::new(),
            span: zero_span(),
            source_id: PLACEHOLDER_SOURCE,
            binding: None,
        }),
    }
}

// --- expressions ---------------------------------------------------------------

fn tr_expr(e: &ast::Expr) -> Expr {
    let depth = EXPR_DEPTH.with(|d| {
        let v = d.get() + 1;
        d.set(v);
        v
    });
    let _guard = DepthGuard;
    if depth > MAX_EXPR_DEPTH {
        // Bail with an inert node — and do NOT render `e` (its `Display` recurses over the whole
        // deep subtree, the very overflow we're avoiding). The statement is discarded upstream.
        DEPTH_EXCEEDED.with(|f| f.set(true));
        return Expr::Opaque {
            sql: String::new(),
            span: None,
        };
    }
    match e {
        ast::Expr::Identifier(ident) if is_variable(ident) => Expr::Placeholder {
            kind: PlaceholderKind::Named(ident.value.to_lowercase()),
            ty: None,
            span: ident_span(ident),
        },
        ast::Expr::Identifier(ident) => Expr::Column(ColumnRef {
            qualifier: None,
            name: name_of(ident),
            span: ident_span(ident),
            binding: None,
            ty: None,
        }),
        // MySQL's scoped system variable, `@@session.sql_mode`, parses as a two-part name.
        ast::Expr::CompoundIdentifier(idents) if is_system_variable(idents) => Expr::Placeholder {
            kind: PlaceholderKind::Named(
                idents
                    .iter()
                    .map(|i| i.value.to_lowercase())
                    .collect::<Vec<_>>()
                    .join("."),
            ),
            ty: None,
            span: conv_span(e.span()),
        },
        ast::Expr::CompoundIdentifier(idents) => {
            let len = idents.len();
            let name = &idents[len - 1];
            Expr::Column(ColumnRef {
                qualifier: (len >= 2).then(|| name_of(&idents[len - 2])),
                name: name_of(name),
                span: ident_span(name),
                binding: None,
                ty: None,
            })
        }
        ast::Expr::Value(v) => tr_value(&v.value, conv_span(v.span)),
        ast::Expr::Nested(inner) => tr_expr(inner),
        ast::Expr::IsNull(inner) => unary(UnaryOp::IsNull, inner, conv_span(e.span())),
        ast::Expr::IsNotNull(inner) => unary(UnaryOp::IsNotNull, inner, conv_span(e.span())),
        // The `IS [NOT] TRUE/FALSE/UNKNOWN` family. None has an operator in the model, but each has
        // an exact definition, so write it out rather than leave it `Opaque` — an unmapped
        // construct makes the whole query undecidable, even against an identical copy. `IS TRUE`
        // and friends are the standard way to force a three-valued predicate down to two values,
        // so they carry the NULL handling that matters here.
        ast::Expr::IsTrue(inner) => bool_test(inner, false, true, conv_span(e.span())),
        ast::Expr::IsNotTrue(inner) => bool_test(inner, false, false, conv_span(e.span())),
        ast::Expr::IsFalse(inner) => bool_test(inner, true, true, conv_span(e.span())),
        ast::Expr::IsNotFalse(inner) => bool_test(inner, true, false, conv_span(e.span())),
        // UNKNOWN *is* NULL for a boolean; the spellings are interchangeable.
        ast::Expr::IsUnknown(inner) => unary(UnaryOp::IsNull, inner, conv_span(e.span())),
        ast::Expr::IsNotUnknown(inner) => unary(UnaryOp::IsNotNull, inner, conv_span(e.span())),
        // `a <=> b` (MySQL/Spark's null-safe equal) has no operator in the model, but it has an
        // exact expansion — the two are NULL together, or neither is and they are equal. Written
        // out rather than left `Opaque`, which would make the whole query undecidable.
        // `(a, b)` — a row constructor. Left opaque it carried the aliases in its text, so the same
        // tuple written against two aliases never compared equal.
        ast::Expr::Tuple(items) => Expr::Tuple(items.iter().map(tr_expr).collect()),
        // `ARRAY[a, b]`, and DuckDB's `[a, b]`: a value its elements decide, in their order. Left
        // opaque, a query building one was not equal to itself.
        ast::Expr::Array(a) => Expr::Function {
            kind: FnKind::Scalar,
            name: Name::new(ARRAY_CONSTRUCTOR, false),
            args: a.elem.iter().map(tr_expr).collect(),
            distinct: false,
            over: None,
            span: conv_span(e.span()),
        },
        ast::Expr::BinaryOp {
            left,
            op: ast::BinaryOperator::Spaceship,
            right,
        } => null_safe_eq(tr_expr(left), tr_expr(right), conv_span(e.span())),
        ast::Expr::BinaryOp { left, op, right } => match map_binop(op) {
            Some(op) => Expr::Binary {
                op,
                left: Box::new(tr_expr(left)),
                right: Box::new(tr_expr(right)),
            },
            None => opaque(e),
        },
        ast::Expr::UnaryOp { op, expr } => match map_unop(op) {
            Some(op) => Expr::Unary {
                op,
                expr: Box::new(tr_expr(expr)),
                span: conv_span(e.span()),
            },
            None => opaque(e),
        },
        // `ESCAPE c` changes what the pattern means — `a!%b ESCAPE '!'` matches a literal `%`
        // where the same pattern without it treats `%` as the wildcard. There is no room for the
        // escape character on `BinaryOp::Like`, so decline rather than read the pattern without it.
        // Measured both ways in `crates/verify/tests/like_escape.rs`.
        ast::Expr::Like {
            escape_char: Some(_),
            ..
        }
        | ast::Expr::ILike {
            escape_char: Some(_),
            ..
        } => opaque(e),
        ast::Expr::Like {
            negated,
            expr,
            pattern,
            ..
        } => Expr::Binary {
            op: if *negated {
                BinaryOp::NotLike
            } else {
                BinaryOp::Like
            },
            left: Box::new(tr_expr(expr)),
            right: Box::new(tr_expr(pattern)),
        },
        ast::Expr::ILike {
            negated: false,
            expr,
            pattern,
            ..
        } => Expr::Binary {
            op: BinaryOp::ILike,
            left: Box::new(tr_expr(expr)),
            right: Box::new(tr_expr(pattern)),
        },
        // `TRY_CAST` / `SAFE_CAST` return NULL where `CAST` raises, so they are not the same
        // expression and `Expr::Cast` has no room for the distinction.
        ast::Expr::Cast {
            kind: ast::CastKind::TryCast | ast::CastKind::SafeCast,
            ..
        } => opaque(e),
        ast::Expr::Cast {
            expr, data_type, ..
        } => Expr::Cast {
            expr: Box::new(tr_expr(expr)),
            ty: Type::from_ast(data_type),
            span: conv_span(e.span()),
        },
        ast::Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => Expr::Case {
            operand: operand.as_ref().map(|o| Box::new(tr_expr(o))),
            whens: conditions
                .iter()
                .map(|cw| (tr_expr(&cw.condition), tr_expr(&cw.result)))
                .collect(),
            else_branch: else_result.as_ref().map(|e| Box::new(tr_expr(e))),
            span: conv_span(e.span()),
        },
        ast::Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(tr_expr(expr)),
            list: list.iter().map(tr_expr).collect(),
            negated: *negated,
        },
        ast::Expr::Between {
            expr,
            negated,
            low,
            high,
        } => Expr::Between {
            expr: Box::new(tr_expr(expr)),
            low: Box::new(tr_expr(low)),
            high: Box::new(tr_expr(high)),
            negated: *negated,
            span: conv_span(e.span()),
        },
        ast::Expr::InSubquery {
            expr,
            subquery,
            negated,
        } => Expr::InSubquery {
            expr: Box::new(tr_expr(expr)),
            subquery: Box::new(tr_query_as_relation(subquery)),
            negated: *negated,
            span: conv_span(e.span()),
        },
        ast::Expr::Exists { subquery, negated } => Expr::Exists {
            subquery: Box::new(tr_query_as_relation(subquery)),
            negated: *negated,
        },
        ast::Expr::AnyOp {
            left,
            compare_op,
            right,
            ..
        } => quantified(left, compare_op, right, false, conv_span(e.span()))
            .unwrap_or_else(|| opaque(e)),
        ast::Expr::AllOp {
            left,
            compare_op,
            right,
        } => quantified(left, compare_op, right, true, conv_span(e.span()))
            .unwrap_or_else(|| opaque(e)),
        ast::Expr::Subquery(q) => {
            Expr::ScalarSubquery(Box::new(tr_query_as_relation(q)), conv_span(e.span()))
        }
        ast::Expr::Function(func) => tr_function(func),
        ast::Expr::Wildcard(tok) => Expr::Wildcard {
            qualifier: None,
            span: conv_span(tok.0.span),
            modifiers: WildcardModifiers::None,
        },
        ast::Expr::QualifiedWildcard(name, tok) => Expr::Wildcard {
            qualifier: Some(object_name_last(name)),
            span: conv_span(tok.0.span),
            modifiers: WildcardModifiers::None,
        },
        // `DATE '1998-09-01'` and friends. Without this these reach `Literal::Typed`'s intended
        // home as `Opaque`, which reads as "not modelled" and makes every query with a date bound
        // undecidable downstream — so the bounded verifier could never tell `<=` from `<` on one.
        ast::Expr::TypedString(ts) => match ts.value.clone().into_string() {
            Some(raw) => Expr::Literal(Literal::Typed {
                ty: Type::from_ast(&ts.data_type),
                raw,
            }),
            None => opaque(e),
        },
        // `INTERVAL '3' MONTH` and friends. Same argument as `TypedString` above: left opaque, an
        // interval makes its whole query undecidable — even against an identical copy, since
        // `expr_eq` refuses to equate two `Opaque`s. Canonicalized to months/days/micros so the
        // spellings converge.
        ast::Expr::Interval(iv) => match interval_parts(iv) {
            Some((months, days, micros)) => Expr::Literal(Literal::Interval {
                months,
                days,
                micros,
            }),
            None => opaque(e),
        },
        // `ts AT TIME ZONE zone` is exactly Postgres's `timezone(zone, ts)`; lower it so the
        // sargability/function rules see the wrapped column instead of an opaque blob.
        ast::Expr::AtTimeZone {
            timestamp,
            time_zone,
        } => Expr::Function {
            kind: FnKind::Unknown,
            name: Name::new("timezone", false),
            args: vec![tr_expr(time_zone), tr_expr(timestamp)],
            distinct: false,
            over: None,
            span: conv_span(e.span()),
        },
        // The SQL-standard special-syntax functions. Each is an ordinary deterministic function
        // with keyword-separated arguments, and left `Opaque` it made every query using it
        // undecidable — even against an identical copy. Lowered to a plain call so the keyword
        // spelling and the comma spelling of the same function are the same expression.
        ast::Expr::Trim {
            expr,
            trim_where,
            trim_what,
            trim_characters,
        } => {
            let name = match trim_where {
                Some(ast::TrimWhereField::Leading) => "ltrim",
                Some(ast::TrimWhereField::Trailing) => "rtrim",
                Some(ast::TrimWhereField::Both) | None => "trim",
            };
            let mut args = vec![tr_expr(expr)];
            // `TRIM(BOTH ' ' FROM x)` spells out the default; a single space is no argument.
            let what = trim_what
                .as_deref()
                .map(tr_expr)
                .filter(|w| !matches!(w, Expr::Literal(Literal::Text(t)) if t == " "));
            args.extend(what);
            args.extend(trim_characters.iter().flatten().map(tr_expr));
            call(name, args, conv_span(e.span()))
        }
        ast::Expr::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => {
            let mut args = vec![tr_expr(expr)];
            args.extend(substring_from.as_deref().map(tr_expr));
            args.extend(substring_for.as_deref().map(tr_expr));
            call("substring", args, conv_span(e.span()))
        }
        ast::Expr::Position { expr, r#in } => call(
            "position",
            vec![tr_expr(expr), tr_expr(r#in)],
            conv_span(e.span()),
        ),
        ast::Expr::Extract { field, expr, .. } => call(
            "extract",
            vec![
                Expr::Literal(Literal::Text(field.to_string().to_ascii_lowercase())),
                tr_expr(expr),
            ],
            conv_span(e.span()),
        ),
        ast::Expr::Ceil { expr, field } => ceil_floor("ceil", expr, field, conv_span(e.span())),
        ast::Expr::Floor { expr, field } => ceil_floor("floor", expr, field, conv_span(e.span())),
        // `a IS NOT DISTINCT FROM b` is the null-safe equality `<=>` already expands to; `IS
        // DISTINCT FROM` is its negation — never NULL, so the plain `NOT` is exact.
        ast::Expr::IsNotDistinctFrom(a, b) => {
            null_safe_eq(tr_expr(a), tr_expr(b), conv_span(e.span()))
        }
        ast::Expr::IsDistinctFrom(a, b) => Expr::Unary {
            op: UnaryOp::Not,
            expr: Box::new(null_safe_eq(tr_expr(a), tr_expr(b), conv_span(e.span()))),
            span: conv_span(e.span()),
        },
        _ => opaque(e),
    }
}

fn call(name: &str, args: Vec<Expr>, span: Span) -> Expr {
    Expr::Function {
        kind: FnKind::Unknown,
        name: Name::new(name, false),
        args,
        distinct: false,
        over: None,
        span,
    }
}

/// `CEIL(x)`, `CEIL(x, scale)` and `CEIL(x TO field)` — the datetime form rounds to a unit, which
/// is a different function from the numeric one, so the unit travels as a text argument.
fn ceil_floor(name: &str, expr: &ast::Expr, field: &ast::CeilFloorKind, span: Span) -> Expr {
    let mut args = vec![tr_expr(expr)];
    match field {
        ast::CeilFloorKind::DateTimeField(f) => {
            args.push(Expr::Literal(Literal::Text(
                f.to_string().to_ascii_lowercase(),
            )));
        }
        ast::CeilFloorKind::Scale(v) => args.push(tr_value(&v.value, conv_span(v.span))),
    }
    call(name, args, span)
}

/// `X IS TRUE` / `IS FALSE` / `IS NOT TRUE` / `IS NOT FALSE`, written out as the two-valued `CASE`
/// they are defined to be. `test_false` picks which of TRUE/FALSE the test is against, `want`
/// whether the answer is affirmed or negated: `X IS NOT FALSE` is `CASE WHEN NOT X THEN FALSE ELSE
/// TRUE END`. The result is never NULL, which is the whole point of the construct.
/// `x OP SOME (S)` is TRUE where some row of `S` compares TRUE, NULL where none does but some
/// comparison is UNKNOWN (a NULL in `S`, or a NULL `x` against a non-empty `S`), else FALSE; `x OP
/// ALL (S)` is FALSE where some row compares FALSE, NULL where none does but some comparison is
/// UNKNOWN, else TRUE (an empty `S` included). Both are written as a `CASE` over two `EXISTS`, each
/// a plain correlated subquery the passes already read: as a condition the `CASE` folds to the
/// first `EXISTS` (or to neither, for `ALL`), and as a value it keeps the three outcomes. `x` is
/// evaluated once per row in the original and once per `EXISTS` here, so a volatile `x` stays
/// opaque; a subquery of more than one column, or a `*`, is not a quantified comparison.
fn quantified(
    left: &ast::Expr,
    op: &ast::BinaryOperator,
    right: &ast::Expr,
    all: bool,
    span: Span,
) -> Option<Expr> {
    let op = map_binop(op)?;
    let x = tr_expr(left);
    if !is_deterministic(&x) {
        return None;
    }
    let ast::Expr::Subquery(query) = right else {
        // An array (`x = ANY (a.codes)`, `x = ANY (ARRAY[..])`): kept as one call, which equals
        // itself and its respellings and nothing else.
        let array = tr_expr(right);
        if !is_deterministic(&array) {
            return None;
        }
        return Some(Expr::Function {
            kind: FnKind::Scalar,
            name: Name::new(QUANTIFIED_ARRAY[usize::from(all)], false),
            args: vec![x, array, Expr::Literal(Literal::Text(format!("{op:?}")))],
            distinct: false,
            over: None,
            span,
        });
    };
    let mut rel = tr_query_as_relation(query);
    let single_named = match &rel {
        Relation::Stage(s) => {
            s.projection.len() == 1 && !matches!(s.projection[0].expr, Expr::Wildcard { .. })
        }
        Relation::SetOp(_) => false,
    };
    if !single_named {
        return None;
    }
    let (alias, column) = (Name::new("_q", true), Name::new("_v", true));
    rename_columns(&mut rel, std::slice::from_ref(&column));
    let compared = Expr::Binary {
        op,
        left: Box::new(x),
        right: Box::new(Expr::Column(ColumnRef {
            qualifier: Some(alias.clone()),
            name: column,
            span,
            binding: None,
            ty: None,
        })),
    };
    let exists = |filter: Expr| Expr::Exists {
        subquery: Box::new(Relation::Stage(Box::new(Stage {
            projection: vec![ProjItem {
                expr: Expr::Literal(Literal::Number("1".into())),
                alias: None,
            }],
            from: Some(From::Relation(RelationRef::Derived {
                subquery: Box::new(rel.clone()),
                alias: alias.clone(),
                lateral: false,
                source_id: PLACEHOLDER_SOURCE,
            })),
            filter: vec![filter],
            ..Stage::default()
        }))),
        negated: false,
    };
    let unknown = Expr::Unary {
        op: UnaryOp::IsNull,
        expr: Box::new(compared.clone()),
        span,
    };
    let decided = if all {
        Expr::Unary {
            op: UnaryOp::Not,
            expr: Box::new(compared),
            span,
        }
    } else {
        compared
    };
    Some(Expr::Case {
        operand: None,
        whens: vec![
            (exists(decided), Expr::Literal(Literal::Bool(!all))),
            (exists(unknown), Expr::Literal(Literal::Null)),
        ],
        else_branch: Some(Box::new(Expr::Literal(Literal::Bool(all)))),
        span,
    })
}

fn bool_test(inner: &ast::Expr, test_false: bool, want: bool, span: Span) -> Expr {
    let mut probe = tr_expr(inner);
    if test_false {
        probe = Expr::Unary {
            op: UnaryOp::Not,
            expr: Box::new(probe),
            span,
        };
    }
    Expr::Case {
        operand: None,
        whens: vec![(probe, Expr::Literal(Literal::Bool(want)))],
        else_branch: Some(Box::new(Expr::Literal(Literal::Bool(!want)))),
        span,
    }
}

fn unary(op: UnaryOp, inner: &ast::Expr, span: Span) -> Expr {
    Expr::Unary {
        op,
        expr: Box::new(tr_expr(inner)),
        span,
    }
}

fn opaque(e: &ast::Expr) -> Expr {
    Expr::Opaque {
        sql: e.to_string(),
        span: None,
    }
}

fn tr_value(v: &ast::Value, span: Span) -> Expr {
    match v {
        ast::Value::Number(s, _) => Expr::Literal(Literal::Number(s.clone())),
        ast::Value::SingleQuotedString(s) | ast::Value::DoubleQuotedString(s) => {
            Expr::Literal(Literal::Text(s.clone()))
        }
        ast::Value::Boolean(b) => Expr::Literal(Literal::Bool(*b)),
        ast::Value::Null => Expr::Literal(Literal::Null),
        ast::Value::Placeholder(p) => Expr::Placeholder {
            kind: classify_placeholder(p),
            ty: None,
            span,
        },
        other => Expr::Opaque {
            sql: other.to_string(),
            span: None,
        },
    }
}

/// `$1` → positional, `:name` / `$name` → named (sigil stripped). A bare `?` never reaches
/// here — the parser pre-pass rewrites it to a positional `$N` first.
fn classify_placeholder(p: &str) -> PlaceholderKind {
    if let Some(rest) = p.strip_prefix('$') {
        if let Ok(n) = rest.parse::<u32>() {
            return PlaceholderKind::Positional(n);
        }
        return PlaceholderKind::Named(rest.to_string());
    }
    PlaceholderKind::Named(p.strip_prefix(':').unwrap_or(p).to_string())
}

/// `a <=> b` as a `CASE`: TRUE when both are NULL, FALSE when exactly one is, `a = b` otherwise.
///
/// The `CASE` form rather than `COALESCE(a = b, …)` because the normalizer already folds `CASE`
/// guards — with a `NOT NULL` operand the two guards collapse to FALSE and the whole thing reduces
/// to the plain comparison, which is what makes `x <=> x` reach `TRUE`.
pub fn null_safe_eq(left: Expr, right: Expr, span: Span) -> Expr {
    // Two shapes need no nullability reasoning at all, and both occur in the wild.
    //
    // `c <=> c` on a *column* is TRUE whatever the row holds: NULL matches NULL, a value matches
    // itself. Restricted to a column reference — `random() <=> random()` is not true, and the model
    // has no way to tell a pure expression from an impure one here.
    if let (Expr::Column(a), Expr::Column(b)) = (&left, &right) {
        // Compared as written: `binding` is filled by resolve, which has not run yet.
        let qual = |c: &ColumnRef| c.qualifier.as_ref().map(|q| q.normalized().to_string());
        if qual(a) == qual(b) && a.name.normalized() == b.name.normalized() {
            return Expr::Literal(Literal::Bool(true));
        }
    }
    // `p <=> TRUE` is "p is TRUE", NULL included — exactly `CASE WHEN p THEN TRUE ELSE FALSE END`,
    // which is how the same predicate gets written without the operator.
    for (probe, other) in [(&left, &right), (&right, &left)] {
        if matches!(probe, Expr::Literal(Literal::Bool(true))) {
            return Expr::Case {
                operand: None,
                whens: vec![(other.clone(), Expr::Literal(Literal::Bool(true)))],
                else_branch: Some(Box::new(Expr::Literal(Literal::Bool(false)))),
                span,
            };
        }
    }
    let is_null = |e: &Expr| Expr::Unary {
        op: UnaryOp::IsNull,
        expr: Box::new(e.clone()),
        span,
    };
    let both_null = Expr::Binary {
        op: BinaryOp::And,
        left: Box::new(is_null(&left)),
        right: Box::new(is_null(&right)),
    };
    let either_null = Expr::Binary {
        op: BinaryOp::Or,
        left: Box::new(is_null(&left)),
        right: Box::new(is_null(&right)),
    };
    Expr::Case {
        operand: None,
        whens: vec![
            (both_null, Expr::Literal(Literal::Bool(true))),
            (either_null, Expr::Literal(Literal::Bool(false))),
        ],
        else_branch: Some(Box::new(Expr::Binary {
            op: BinaryOp::Eq,
            left: Box::new(left),
            right: Box::new(right),
        })),
        span,
    }
}

fn map_binop(op: &ast::BinaryOperator) -> Option<BinaryOp> {
    use ast::BinaryOperator as B;
    Some(match op {
        B::Eq => BinaryOp::Eq,
        B::NotEq => BinaryOp::NotEq,
        B::Lt => BinaryOp::Lt,
        B::LtEq => BinaryOp::LtEq,
        B::Gt => BinaryOp::Gt,
        B::GtEq => BinaryOp::GtEq,
        B::Plus => BinaryOp::Plus,
        B::Minus => BinaryOp::Minus,
        B::Multiply => BinaryOp::Multiply,
        B::Divide => BinaryOp::Divide,
        B::Modulo => BinaryOp::Modulo,
        B::And => BinaryOp::And,
        B::Or => BinaryOp::Or,
        B::StringConcat => BinaryOp::Concat,

        // Postgres spells `LIKE` as an operator too. Exact synonyms, so mapping them onto the
        // keyword forms makes `a ~~ 'x%'` and `a LIKE 'x%'` the same predicate rather than two
        // things that never compare.
        B::PGLikeMatch => BinaryOp::Like,
        B::PGILikeMatch => BinaryOp::ILike,
        B::PGNotLikeMatch => BinaryOp::NotLike,

        // The rest keep their symbol. The model has no semantics for them, but `Other` carries the
        // operator faithfully, and that is the whole difference between "undecidable" and "the same
        // query is the same query": an unmapped operator used to make the *expression* `Opaque`, and
        // `expr_eq` refuses two opaques — so a query containing `->>` or `~` did not match itself.
        B::PGNotILikeMatch => BinaryOp::Other("!~~*"),
        B::PGRegexMatch => BinaryOp::Other("~"),
        B::PGRegexIMatch => BinaryOp::Other("~*"),
        B::PGRegexNotMatch => BinaryOp::Other("!~"),
        B::PGRegexNotIMatch => BinaryOp::Other("!~*"),
        B::BitwiseAnd => BinaryOp::Other("&"),
        B::BitwiseOr => BinaryOp::Other("|"),
        // Both spellings of `^`. sqlparser reads it as `PGExp` on Postgres, where it is
        // exponentiation, and as `BitwiseXor` on the engines where it is a bitwise XOR; the model
        // keeps the symbol either way and the rules supply the per-dialect meaning. Left unmapped,
        // `PGExp` made the whole expression `Opaque`, so the one dialect where `^` is arithmetic
        // was the one dialect no rule could see it on.
        B::BitwiseXor | B::PGExp => BinaryOp::Other("^"),
        B::PGBitwiseShiftLeft => BinaryOp::Other("<<"),
        B::PGBitwiseShiftRight => BinaryOp::Other(">>"),
        B::Xor => BinaryOp::Other("XOR"),
        B::Overlaps => BinaryOp::Other("OVERLAPS"),
        B::MyIntegerDivide => BinaryOp::Other("DIV"),
        B::Arrow => BinaryOp::Other("->"),
        B::LongArrow => BinaryOp::Other("->>"),
        B::HashArrow => BinaryOp::Other("#>"),
        B::HashLongArrow => BinaryOp::Other("#>>"),
        B::AtArrow => BinaryOp::Other("@>"),
        B::ArrowAt => BinaryOp::Other("<@"),
        _ => return None,
    })
}

fn map_unop(op: &ast::UnaryOperator) -> Option<UnaryOp> {
    use ast::UnaryOperator as U;
    Some(match op {
        U::Not => UnaryOp::Not,
        U::Minus => UnaryOp::Minus,
        U::Plus => UnaryOp::Plus,
        _ => return None,
    })
}

fn tr_function(func: &ast::Function) -> Expr {
    // Clauses the model has no place for. Each one changes the value the call produces, so reading
    // the call without them is reading a different query: `array_agg(x ORDER BY y)` is not
    // `array_agg(x)`, and `percentile_cont(0.5) WITHIN GROUP (ORDER BY a)` is not the same as over
    // `b`. Declining is the honest answer until they are modelled — `Opaque` carries the original
    // SQL, so two spellings that differ stay different and two that match still match.
    let ordered = deterministic_aggregate_order(func);
    let percentile_key = percentile_key(func);
    let unmodelled_clauses = match &func.args {
        ast::FunctionArguments::List(list) => !list.clauses.is_empty() && ordered.is_none(),
        _ => false,
    };
    if (!func.within_group.is_empty() && percentile_key.is_none())
        || func.null_treatment.is_some()
        || unmodelled_clauses
        || !matches!(func.parameters, ast::FunctionArguments::None)
    {
        return Expr::Opaque {
            sql: func.to_string(),
            span: Some(conv_span(func.span())),
        };
    }
    let (args, distinct) = match &func.args {
        ast::FunctionArguments::None => (Vec::new(), false),
        ast::FunctionArguments::Subquery(q) => (
            vec![Expr::ScalarSubquery(
                Box::new(tr_query_as_relation(q)),
                conv_span(q.span()),
            )],
            false,
        ),
        ast::FunctionArguments::List(list) => {
            let distinct = matches!(
                list.duplicate_treatment,
                Some(ast::DuplicateTreatment::Distinct)
            );
            let mut args: Vec<Expr> = list.args.iter().map(tr_function_arg).collect();
            args.extend(ordered.into_iter().flatten().map(|k| order_marker(k, true)));
            args.extend(percentile_key.map(|k| {
                let mut marker = order_marker(k, false);
                if let (Some(p), Expr::Function { args, .. }) = (&func.filter, &mut marker) {
                    args[0] = Expr::Case {
                        operand: None,
                        whens: vec![(tr_expr(p), args[0].clone())],
                        else_branch: None,
                        span: zero_span(),
                    };
                }
                marker
            }));
            (args, distinct)
        }
    };
    // A window named in the query's `WINDOW` clause is its definition; one that cannot be resolved
    // leaves the call opaque, never compared as some other window.
    let over = match &func.over {
        None => None,
        Some(w) => {
            let spec = match w {
                ast::WindowType::WindowSpec(ws) => refine(ws, window_named),
                ast::WindowType::NamedWindow(name) => window_named(name),
            };
            let Some(spec) = spec else {
                return Expr::Opaque {
                    sql: func.to_string(),
                    span: None,
                };
            };
            Some(spec)
        }
    };
    let call = Expr::Function {
        kind: FnKind::Unknown,
        name: object_name_last(&func.name),
        args,
        distinct,
        over,
        span: conv_span(func.span()),
    };
    match &func.filter {
        Some(p) if percentile_key.is_none() => filtered_aggregate(call, tr_expr(p)),
        _ => call,
    }
}

/// The in-call `ORDER BY` of `string_agg` or `array_agg`, when it decides the value: the aggregated
/// expression reads only columns that are among its keys ([`decided_by`]), so rows the keys tie
/// carry the same value and are concatenated alike in any order, and the delimiter, if any, is a
/// literal. Otherwise the value can differ from one run to the next, and the call stays `Opaque`,
/// which no query equals, not even itself.
fn deterministic_aggregate_order(func: &ast::Function) -> Option<&[ast::OrderByExpr]> {
    let ast::FunctionArguments::List(list) = &func.args else {
        return None;
    };
    let [ast::FunctionArgumentClause::OrderBy(keys)] = list.clauses.as_slice() else {
        return None;
    };
    let name = object_name_last(&func.name).normalized();
    fn unnamed(a: &ast::FunctionArg) -> Option<&ast::Expr> {
        match a {
            ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e)) => Some(e),
            _ => None,
        }
    }
    let (value, delimiter_literal) = match (name.as_str(), list.args.as_slice()) {
        ("array_agg", [v]) => (unnamed(v)?, true),
        ("string_agg", [v, d]) => (unnamed(v)?, matches!(unnamed(d)?, ast::Expr::Value(_))),
        _ => return None,
    };
    (delimiter_literal && decided_by(value, keys)).then_some(keys.as_slice())
}

/// The one `WITHIN GROUP (ORDER BY ..)` key of `percentile_cont(f)` or `percentile_disc(f)` with a
/// literal fraction and no `OVER`. A percentile's value depends only on the values ordered, not on
/// the order rows arrive in or on where NULLs go (it skips them), so it is the same on every run.
/// For the same reason `FILTER (WHERE p)` is the key `CASE WHEN p THEN key END`: the rows `p`
/// rejects order a NULL, which the percentile skips. The generic `FILTER` rewrite would guard the
/// first argument, which here is the fraction.
fn percentile_key(func: &ast::Function) -> Option<&ast::OrderByExpr> {
    let [key] = func.within_group.as_slice() else {
        return None;
    };
    let ast::FunctionArguments::List(list) = &func.args else {
        return None;
    };
    let name = object_name_last(&func.name).normalized();
    let literal_fraction = matches!(
        list.args.as_slice(),
        [ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(
            ast::Expr::Value(_)
        ))]
    );
    (matches!(name.as_str(), "percentile_cont" | "percentile_disc")
        && literal_fraction
        && list.clauses.is_empty()
        && list.duplicate_treatment.is_none()
        && func.over.is_none())
    .then_some(key)
}

/// A plain column name as written, part by part (`e.ename`, `ename`), or `None` for anything else.
fn column_parts(e: &ast::Expr) -> Option<Vec<(String, Option<char>)>> {
    match e {
        ast::Expr::Identifier(i) => Some(vec![(i.value.clone(), i.quote_style)]),
        ast::Expr::CompoundIdentifier(is) => Some(
            is.iter()
                .map(|i| (i.value.clone(), i.quote_style))
                .collect(),
        ),
        _ => None,
    }
}

/// Whether `value` is the same for every row that ties on `keys`: every part of it is a key as
/// written (`ta.kind::text` ordered by `ta.kind::text`) or reads only columns that are keys written
/// as plain columns, through operators, casts, literals and calls that give the same result each
/// time. A key computed from a column does not decide that column (`lower(name)` ties `ann` and
/// `ANN`). Anything else is read as undecided, and the call
/// stays `Opaque`. Walked in place, with nothing cloned or printed: the tokenizer bundle carries this
/// code, and `Clone` or `Display` of the whole parser tree would come with it.
fn decided_by(value: &ast::Expr, keys: &[ast::OrderByExpr]) -> bool {
    fn columns(
        e: &ast::Expr,
        keys: &[ast::OrderByExpr],
        out: &mut Vec<Vec<(String, Option<char>)>>,
    ) -> bool {
        if keys.iter().any(|k| k.expr == *e) {
            return true;
        }
        match e {
            ast::Expr::Identifier(_) | ast::Expr::CompoundIdentifier(_) => {
                out.extend(column_parts(e));
                true
            }
            ast::Expr::Value(_) => true,
            ast::Expr::BinaryOp { left, right, .. } => {
                columns(left, keys, out) && columns(right, keys, out)
            }
            ast::Expr::UnaryOp { expr, .. }
            | ast::Expr::Nested(expr)
            | ast::Expr::Cast { expr, .. } => columns(expr, keys, out),
            ast::Expr::Function(f) => {
                let ast::FunctionArguments::List(list) = &f.args else {
                    return false;
                };
                let name = object_name_last(&f.name).normalized();
                f.over.is_none()
                    && f.filter.is_none()
                    && f.within_group.is_empty()
                    && list.clauses.is_empty()
                    && !super::expr::VOLATILE_FNS.contains(&name.as_str())
                    && list.args.iter().all(|a| match a {
                        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e)) => {
                            columns(e, keys, out)
                        }
                        _ => false,
                    })
            }
            _ => false,
        }
    }
    let mut read = Vec::new();
    if !columns(value, keys, &mut read) {
        return false;
    }
    let ordered: Vec<_> = keys.iter().filter_map(|k| column_parts(&k.expr)).collect();
    read.iter().all(|c| ordered.contains(c))
}

/// One in-call `ORDER BY` key, written as a trailing argument of its aggregate so that every walk,
/// substitution and comparison of the call's arguments reaches it, and a call ordered differently
/// is a different call. Its name, [`AGGREGATE_ORDER_KEY`], cannot be written in SQL. An unwritten
/// direction is ascending on every engine; where the NULLs go is left as written, since that
/// default differs by engine.
fn order_marker(obe: &ast::OrderByExpr, nulls_matter: bool) -> Expr {
    let k = tr_order_key(obe);
    let text = |t: &str| Expr::Literal(Literal::Text(t.to_string()));
    Expr::Function {
        kind: FnKind::Scalar,
        name: Name::new(AGGREGATE_ORDER_KEY, false),
        args: vec![
            k.expr,
            text(match k.direction {
                Direction::Desc => "desc",
                Direction::Asc | Direction::Default => "asc",
            }),
            text(match k.nulls {
                NullsOrder::First if nulls_matter => "nulls first",
                NullsOrder::Last if nulls_matter => "nulls last",
                _ => "nulls default",
            }),
        ],
        distinct: false,
        over: None,
        span: zero_span(),
    }
}

/// `AGG(x) FILTER (WHERE p)` becomes `AGG(CASE WHEN p THEN x END)`, which is what it means: the
/// rows the predicate rejects contribute nothing, because every aggregate skips NULL arguments.
/// `COUNT(*)` has no argument to guard, so it counts a literal instead. Measured both ways on
/// Postgres in `crates/verify/tests/aggregate_filter.rs`.
///
/// Desugaring rather than carrying a `filter` field on [`Expr::Function`] is deliberate. The clause
/// used to be dropped here entirely, which made the equalizer prove `COUNT(*) FILTER (WHERE p)`
/// equal to `COUNT(*)`; a field would fix that only for the passes that remembered to compare it,
/// and there are 48 places that build a `Function`. As an ordinary argument expression it cannot be
/// overlooked — every walker, key and comparison already handles it.
fn filtered_aggregate(call: Expr, pred: Expr) -> Expr {
    let Expr::Function {
        kind: _,
        name,
        args,
        distinct,
        over,
        span,
    } = call
    else {
        return call;
    };
    let guard = |value: Expr| Expr::Case {
        operand: None,
        whens: vec![(pred.clone(), value)],
        else_branch: None,
        span,
    };
    let args = match args.split_first() {
        // `COUNT(*)`: the wildcard is not a value, so guard a literal in its place.
        None => vec![guard(Expr::Literal(Literal::Number("1".into())))],
        Some((Expr::Wildcard { .. }, rest)) => {
            std::iter::once(guard(Expr::Literal(Literal::Number("1".into()))))
                .chain(rest.iter().cloned())
                .collect()
        }
        Some((first, rest)) => std::iter::once(guard(first.clone()))
            .chain(rest.iter().cloned())
            .collect(),
    };
    Expr::Function {
        kind: FnKind::Unknown,
        name,
        args,
        distinct,
        over,
        span,
    }
}

/// Canonicalize an `INTERVAL` literal to (months, days, micros), or decline.
///
/// Months and days stay separate on purpose: a month is 28-31 days depending on where it lands, so
/// collapsing them would make `date + INTERVAL '1' MONTH` foldable to a wrong answer. Anything not
/// confidently interpretable — a range (`DAY TO SECOND`), a declared precision, an expression
/// rather than a literal — declines to `Opaque` rather than guessing.
pub(crate) fn interval_parts(iv: &ast::Interval) -> Option<(i64, i64, i64)> {
    if iv.last_field.is_some()
        || iv.leading_precision.is_some()
        || iv.fractional_seconds_precision.is_some()
    {
        return None;
    }
    let ast::Expr::Value(v) = &*iv.value else {
        return None;
    };
    let text = v.clone().into_string()?;
    match &iv.leading_field {
        // `INTERVAL '3' MONTH` — the unit is the leading field.
        Some(field) => {
            // `WEEK` is not one of the standard leading fields, and Postgres does not error on it
            // — `INTERVAL '1' WEEK` evaluates to **one second** (verified on PG 16), not seven
            // days. Engines that disagree about a spelling are exactly what this must not guess at.
            // Likewise `INTERVAL '1' MICROSECOND`: DuckDB reads it, Postgres rejects it as a syntax
            // error (measured), so it stays opaque; the sub-second units are read only in the text.
            if matches!(
                field,
                ast::DateTimeField::Week(_)
                    | ast::DateTimeField::Microsecond
                    | ast::DateTimeField::Microseconds
                    | ast::DateTimeField::Millisecond
                    | ast::DateTimeField::Milliseconds
            ) {
                return None;
            }
            scale(text.trim().parse::<i64>().ok()?, field)
        }
        // `INTERVAL '3 months'` — the unit rides inside the string, possibly several times.
        None => {
            let mut acc = (0, 0, 0);
            let mut parts = text.split_whitespace();
            while let Some(mut n) = parts.next() {
                // Postgres reads a lone `-` as the sign of the next number: `'1 month - 1 day'` is
                // one month less a day. DuckDB rejects that text.
                let mut sign = 1;
                if n == "-" {
                    sign = -1;
                    n = parts.next()?;
                }
                let unit = parts.next()?;
                let (m, d, u) = scale(sign * n.parse::<i64>().ok()?, &unit_field(unit)?)?;
                acc = (acc.0 + m, acc.1 + d, acc.2 + u);
            }
            (acc != (0, 0, 0) || !text.trim().is_empty()).then_some(acc)
        }
    }
}

pub(crate) fn unit_field(word: &str) -> Option<ast::DateTimeField> {
    // The short sub-second spellings first: stripping the plural `s` would turn `ms` into `m`, which
    // Postgres reads as minutes. Both engines that take units in the text, Postgres and DuckDB, read
    // these the same way (measured: `'2 ms'` is two milliseconds, `'1 us'` one microsecond on both).
    match word.to_ascii_lowercase().as_str() {
        "us" | "usec" | "usecs" => return Some(ast::DateTimeField::Microsecond),
        "ms" | "msec" | "msecs" => return Some(ast::DateTimeField::Millisecond),
        _ => {}
    }
    Some(
        match word.trim_end_matches('s').to_ascii_lowercase().as_str() {
            "microsecond" => ast::DateTimeField::Microsecond,
            "millisecond" => ast::DateTimeField::Millisecond,
            "year" => ast::DateTimeField::Year,
            "month" | "mon" => ast::DateTimeField::Month,
            "week" => ast::DateTimeField::Week(None),
            "day" => ast::DateTimeField::Day,
            "hour" => ast::DateTimeField::Hour,
            "minute" | "min" => ast::DateTimeField::Minute,
            "second" | "sec" => ast::DateTimeField::Second,
            _ => return None,
        },
    )
}

fn scale(n: i64, field: &ast::DateTimeField) -> Option<(i64, i64, i64)> {
    const M: i64 = 1_000_000;
    Some(match field {
        ast::DateTimeField::Year => (n.checked_mul(12)?, 0, 0),
        ast::DateTimeField::Month => (n, 0, 0),
        ast::DateTimeField::Week(None) => (0, n.checked_mul(7)?, 0),
        ast::DateTimeField::Day => (0, n, 0),
        ast::DateTimeField::Hour => (0, 0, n.checked_mul(3_600)?.checked_mul(M)?),
        ast::DateTimeField::Minute => (0, 0, n.checked_mul(60)?.checked_mul(M)?),
        ast::DateTimeField::Second => (0, 0, n.checked_mul(M)?),
        ast::DateTimeField::Millisecond | ast::DateTimeField::Milliseconds => {
            (0, 0, n.checked_mul(1_000)?)
        }
        ast::DateTimeField::Microsecond | ast::DateTimeField::Microseconds => (0, 0, n),
        _ => return None,
    })
}

fn tr_function_arg(arg: &ast::FunctionArg) -> Expr {
    let fae = match arg {
        ast::FunctionArg::Unnamed(fae) => fae,
        // A named argument binds to a parameter, so `f(a => 1)` and `f(b => 1)` are different
        // calls. The name has nowhere to live on the lowered expression, so keep the whole
        // argument verbatim — two spellings that differ stay different.
        ast::FunctionArg::Named { .. } | ast::FunctionArg::ExprNamed { .. } => {
            return Expr::Opaque {
                sql: arg.to_string(),
                span: None,
            }
        }
    };
    match fae {
        ast::FunctionArgExpr::Expr(e) => tr_expr(e),
        ast::FunctionArgExpr::QualifiedWildcard(name) => Expr::Wildcard {
            qualifier: Some(object_name_last(name)),
            span: zero_span(),
            modifiers: WildcardModifiers::None,
        },
        ast::FunctionArgExpr::WildcardWithOptions(opts) => Expr::Wildcard {
            qualifier: None,
            span: conv_span(opts.wildcard_token.0.span),
            modifiers: tr_wildcard_modifiers(opts),
        },
        ast::FunctionArgExpr::Wildcard => Expr::Wildcard {
            qualifier: None,
            span: zero_span(),
            modifiers: WildcardModifiers::None,
        },
    }
}

fn tr_window_spec(ws: &ast::WindowSpec) -> WindowSpec {
    WindowSpec {
        partition_by: ws.partition_by.iter().map(tr_expr).collect(),
        order_by: ws.order_by.iter().map(tr_order_key).collect(),
        frame: ws.window_frame.as_ref().map(tr_window_frame),
    }
}

fn tr_window_frame(f: &ast::WindowFrame) -> WindowFrame {
    WindowFrame {
        units: match f.units {
            ast::WindowFrameUnits::Rows => FrameUnits::Rows,
            ast::WindowFrameUnits::Range => FrameUnits::Range,
            ast::WindowFrameUnits::Groups => FrameUnits::Groups,
        },
        start: tr_frame_bound(&f.start_bound),
        // No end bound is the `ROWS 1 PRECEDING` shorthand, which means `CURRENT ROW`.
        end: f
            .end_bound
            .as_ref()
            .map_or(FrameBound::CurrentRow, tr_frame_bound),
    }
}

fn tr_frame_bound(b: &ast::WindowFrameBound) -> FrameBound {
    match b {
        ast::WindowFrameBound::CurrentRow => FrameBound::CurrentRow,
        ast::WindowFrameBound::Preceding(e) => {
            FrameBound::Preceding(e.as_ref().map(|x| Box::new(tr_expr(x))))
        }
        ast::WindowFrameBound::Following(e) => {
            FrameBound::Following(e.as_ref().map(|x| Box::new(tr_expr(x))))
        }
    }
}

fn tr_order_key(obe: &ast::OrderByExpr) -> OrderKey {
    OrderKey {
        expr: tr_expr(&obe.expr),
        direction: match obe.options.asc {
            Some(true) => Direction::Asc,
            Some(false) => Direction::Desc,
            None => Direction::Default,
        },
        nulls: match obe.options.nulls_first {
            Some(true) => NullsOrder::First,
            Some(false) => NullsOrder::Last,
            None => NullsOrder::Default,
        },
    }
}

// --- DML -----------------------------------------------------------------------

fn tr_delete(d: &ast::Delete) -> Delete {
    let tables = match &d.from {
        ast::FromTable::WithFromKeyword(t) | ast::FromTable::WithoutKeyword(t) => t,
    };
    let (target, span) = tables
        .first()
        .map(|twj| table_factor_target(&twj.relation))
        .unwrap_or_else(|| (unknown_table(), zero_span()));
    let mut filter = Vec::new();
    if let Some(sel) = &d.selection {
        split_and(sel, &mut filter, 0);
    }
    Delete {
        target,
        filter,
        span,
    }
}

fn tr_update(u: &ast::Update) -> Update {
    let (target, span) = table_factor_target(&u.table.relation);
    let mut filter = Vec::new();
    if let Some(sel) = &u.selection {
        split_and(sel, &mut filter, 0);
    }
    Update {
        target,
        assignments: u
            .assignments
            .iter()
            .map(|a| Assignment {
                column: assignment_target_name(&a.target),
                value: tr_expr(&a.value),
            })
            .collect(),
        from: None,
        filter,
        span,
    }
}

fn tr_insert(i: &ast::Insert) -> Insert {
    let target = match &i.table {
        ast::TableObject::TableName(name) => object_name_to_table(name),
        other => TableName {
            schema: None,
            name: Name::new(other.to_string(), false),
        },
    };
    let source = match &i.source {
        Some(q) => match &*q.body {
            ast::SetExpr::Values(values) => InsertSource::Values(
                values
                    .rows
                    .iter()
                    .map(|row| row.iter().map(tr_expr).collect())
                    .collect(),
            ),
            _ => InsertSource::Query(Box::new(translate_query(q))),
        },
        None => InsertSource::Values(Vec::new()),
    };
    Insert {
        target,
        columns: i.columns.iter().map(object_name_last).collect(),
        source,
    }
}

fn table_factor_target(tf: &ast::TableFactor) -> (TableName, Span) {
    match tf {
        ast::TableFactor::Table { name, .. } => {
            (object_name_to_table(name), object_name_span(name))
        }
        other => (
            TableName {
                schema: None,
                name: Name::new(other.to_string(), false),
            },
            zero_span(),
        ),
    }
}

fn assignment_target_name(t: &ast::AssignmentTarget) -> Name {
    match t {
        ast::AssignmentTarget::ColumnName(name) => object_name_last(name),
        ast::AssignmentTarget::Tuple(names) => names
            .first()
            .map(object_name_last)
            .unwrap_or_else(unknown_name),
    }
}

// --- helpers -------------------------------------------------------------------

/// Split a boolean expression on top-level `AND` into its conjuncts.
///
/// Depth-capped like [`tr_expr`], and for the same reason twice over. A long `AND` chain nests as
/// deeply as a long `OR` chain, but flattening it here used to escape the cap: this function
/// recursed the whole left spine unguarded, and then handed the rules a conjunct list as long as
/// the chain. Rules that compare conjuncts pairwise (`duplicate-predicate`,
/// `contradictory-predicates`) are quadratic in that length, so a 1 MB `AND` chain took over ten
/// minutes where the same chain of `OR` was declined in 0.3 s. Both are now declined at the same
/// depth.
fn split_and(e: &ast::Expr, out: &mut Vec<Expr>, depth: u32) {
    if depth > MAX_EXPR_DEPTH {
        DEPTH_EXCEEDED.with(|f| f.set(true));
        return;
    }
    if let ast::Expr::BinaryOp {
        left,
        op: ast::BinaryOperator::And,
        right,
    } = e
    {
        split_and(left, out, depth + 1);
        split_and(right, out, depth + 1);
    } else {
        out.push(tr_expr(e));
    }
}

/// `@x` (a variable, or a SQL Server parameter) and `@@x` (a system variable). Only the SQL Server
/// and MySQL grammars let `@` start an identifier; the others parse `@x` as a placeholder already.
/// Quoted (`"@x"`, `[@x]`) it is a column's real name. Folded to lower case: all three engines read
/// `@X` and `@x` as one variable under their default settings (phase AT, D4).
fn is_variable(ident: &ast::Ident) -> bool {
    ident.quote_style.is_none() && ident.value.starts_with('@')
}

fn is_system_variable(idents: &[ast::Ident]) -> bool {
    idents
        .first()
        .is_some_and(|i| i.quote_style.is_none() && i.value.starts_with("@@"))
}

fn name_of(ident: &ast::Ident) -> Name {
    Name::new(ident.value.clone(), ident.quote_style.is_some())
}

fn object_name_idents(name: &ast::ObjectName) -> Vec<&ast::Ident> {
    name.0.iter().filter_map(|p| p.as_ident()).collect()
}

fn object_name_last(name: &ast::ObjectName) -> Name {
    object_name_idents(name)
        .last()
        .map(|i| name_of(i))
        .unwrap_or_else(|| Name::new(name.to_string(), false))
}

fn object_name_to_table(name: &ast::ObjectName) -> TableName {
    let idents = object_name_idents(name);
    match idents.len() {
        0 => TableName {
            schema: None,
            name: Name::new(name.to_string(), false),
        },
        1 => TableName {
            schema: None,
            name: name_of(idents[0]),
        },
        n => TableName {
            schema: Some(name_of(idents[n - 2])),
            name: name_of(idents[n - 1]),
        },
    }
}

fn object_name_span(name: &ast::ObjectName) -> Span {
    object_name_idents(name)
        .last()
        .map(|i| ident_span(i))
        .unwrap_or_else(zero_span)
}

fn unknown_table() -> TableName {
    TableName {
        schema: None,
        name: unknown_name(),
    }
}

fn unknown_name() -> Name {
    Name::new("«unknown»", false)
}

fn ident_span(ident: &ast::Ident) -> Span {
    conv_span(ident.span)
}

fn conv_span(s: SqlSpan) -> Span {
    Span::new(conv_loc(s.start), conv_loc(s.end))
}

fn conv_loc(l: SqlLoc) -> Location {
    Location {
        line: l.line,
        column: l.column,
    }
}

fn zero_span() -> Span {
    let z = Location { line: 0, column: 0 };
    Span::new(z, z)
}

#[cfg(test)]
mod tests {
    use super::{classify_placeholder, PlaceholderKind};

    #[test]
    fn classifies_positional() {
        assert_eq!(classify_placeholder("$1"), PlaceholderKind::Positional(1));
        assert_eq!(classify_placeholder("$42"), PlaceholderKind::Positional(42));
    }

    #[test]
    fn classifies_named() {
        assert_eq!(
            classify_placeholder(":name"),
            PlaceholderKind::Named("name".to_string())
        );
        assert_eq!(
            classify_placeholder("$name"),
            PlaceholderKind::Named("name".to_string())
        );
    }
}
