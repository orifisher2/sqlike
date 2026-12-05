//! Resolution — binds every column reference to the FROM source that provides it,
//! using a scope stack so correlated subqueries and LATERAL bind to enclosing
//! sources. With a [`Schema`] it is additionally *schema-aware*: it checks column
//! existence, fills types, and flags typos.
//!
//! Soundness over completeness: a check only fires when it can be certain. If a
//! source's columns aren't known (a CTE, a derived subquery), references that might
//! belong to it are left unbound rather than flagged. See `docs/phase-4.md`.

use std::collections::{HashMap, HashSet};

use crate::dialect::Dialect;
use crate::parser::{parse, Location};
use crate::schema::Schema;

use super::expr::{BinaryOp, Binding, ColumnRef, Expr, SourceId};
use super::name::Name;
use super::query::{Analyzed, Query};
use super::stage::{Distinct, From, JoinConstraint, Relation, RelationRef, SourceBinding, Stage};
use super::translate::translate;
use super::ty::Type;

/// Real-name typo suggestions for a query's unresolved references, by source location.
///
/// The tokenizing client recomputes these locally (Decision 6, `docs/14`): the server only
/// sees opaque tokens, so every reference looks like `vqtN` and its `closest()` is meaningless.
/// This reruns exactly the `parse → translate → resolve` the engine does, but keeps only each
/// resolve error's real-name suggestion paired with where it occurred.
pub fn resolve_suggestions(
    sql: &str,
    schema_ddl: Option<&str>,
    dialect: Dialect,
) -> Vec<(Location, String)> {
    let schema = schema_ddl.and_then(|ddl| Schema::from_ddl_with(ddl, dialect).ok());
    let Ok(statements) = parse(sql, dialect) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for stmt in &statements {
        if let Analyzed::Query(q) = translate(stmt) {
            if let Err(errors) = resolve_with(q, schema.as_ref(), dialect) {
                out.extend(
                    errors
                        .into_iter()
                        .filter_map(|e| e.suggestion.map(|s| (e.location, s))),
                );
            }
        }
    }
    out
}

/// A query whose references have been resolved. Only constructible here, so analysis
/// modules can only ever be handed a resolved tree.
#[derive(Debug)]
pub struct ResolvedQuery(Query);

impl ResolvedQuery {
    pub fn query(&self) -> &Query {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveErrorKind {
    UnknownQualifier,
    AmbiguousQualifier,
    UnknownTable,
    UnknownColumn,
    AmbiguousColumn,
}

/// A reference that could not be resolved. `suggestion` is the closest in-scope name,
/// for typos.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveError {
    pub kind: ResolveErrorKind,
    pub message: String,
    pub location: Location,
    pub suggestion: Option<String>,
    /// Whether this error alone proves the query does not run on the engine. True for every kind
    /// except an `UnknownColumn` checked against a source whose columns we modelled rather than
    /// read from the schema (a derived table, `VALUES`, a CTE, a set-op): there the column set is
    /// ours, not the engine's, so a "missing" column is our modelling gap, not a real error.
    /// Read by the equivalence comparator; the analyzer's findings ignore it.
    pub proves_invalid: bool,
}

/// Resolve a query. With `schema = None` this is structural only; with a schema it
/// also checks column/table existence and fills types. Returns the resolved tree, or
/// every unresolved reference found.
/// Resolve under Postgres. Shim over [`resolve_with`] — keeps existing callers terse.
pub fn resolve(query: Query, schema: Option<&Schema>) -> Result<ResolvedQuery, Vec<ResolveError>> {
    resolve_with(query, schema, Dialect::Postgres)
}

/// Resolve under `dialect` — needed for dialect-specific names (e.g. SQLite's `rowid`).
pub fn resolve_with(
    mut query: Query,
    schema: Option<&Schema>,
    dialect: Dialect,
) -> Result<ResolvedQuery, Vec<ResolveError>> {
    let mut r = Resolver {
        next_id: 0,
        errors: Vec::new(),
        schema,
        dialect,
        cte_names: HashSet::new(),
        cte_columns: HashMap::new(),
    };
    r.resolve_query(&mut query, &[]);
    if r.errors.is_empty() {
        Ok(ResolvedQuery(query))
    } else {
        Err(r.errors)
    }
}

/// A FROM source visible during resolution.
#[derive(Clone)]
struct SourceEntry {
    id: SourceId,
    /// The id the source carried *before* this resolve renumbered it. A tree that is re-resolved
    /// after rewriting (`normalize::run`) still holds bindings in the old numbering; a bound
    /// reference is matched to its source through this, not by name, so a rewrite that moved it
    /// into a scope with a same-named table cannot capture it.
    prior: SourceId,
    /// Normalized alias, or table name when no alias.
    name: Option<String>,
    /// `Some` for a base table found in the schema (normalized column name + type);
    /// `None` when the column set isn't known (CTE, derived subquery, no schema).
    columns: Option<Vec<(String, Type)>>,
    /// `t AS t0 (a0, b0)`: alias-column name → the real column it stands for, both normalized.
    /// Only fillable when the schema knows the table; a reference through an alias name is
    /// rewritten to the real one when bound, so every later pass sees the table's own spelling.
    renames: HashMap<String, String>,
    /// Whether unknown columns are **inherent** to this source (a CTE, a derived subquery, a table
    /// function) rather than merely a schema we were not given. The distinction matters only in one
    /// place — [`Resolver::qualifier_may_be_a_field`] — and it is the whole difference between
    /// `bbox.xmin` over `read_parquet(…)`, which may be a struct field, and `x.id FROM users u`,
    /// which is a typo whichever way you look at it.
    opaque: bool,
}

/// How many items of the innermost scope's projection carry alias `a`, which one of them names.
fn alias_count<'a>(scopes: &'a mut [Scope], a: &str) -> &'a mut usize {
    let scope = scopes.last_mut().expect("the stage's own scope");
    scope
        .aliases
        .get_mut(a)
        .expect("counted when the scope was built")
}

#[derive(Clone, Default)]
struct Scope {
    sources: Vec<SourceEntry>,
    /// Projection aliases of the owning stage (for ORDER BY / HAVING alias refs), with how many
    /// items carry each: an item hides one copy of its own while it resolves.
    aliases: HashMap<String, usize>,
    /// Whether an alias shadows a same-named source column (`ORDER BY`, where the output column
    /// wins) or only names what no source provides (`ON`/`WHERE`).
    aliases_first: bool,
    /// Column names merged by a `USING`/`NATURAL` join — an unqualified reference to one is
    /// the single coalesced column, so it is not ambiguous across the joined sources.
    merged: HashSet<String>,
    /// Output names of the stage's *unaliased* bare-column projections (`SELECT d1.w` exposes `w`),
    /// set only while `ORDER BY` / `DISTINCT ON` resolve. Postgres binds a simple name there to an
    /// output column before the inputs; this resolver tries the inputs first and consults these only
    /// when they are ambiguous, which changes nothing that resolved before and admits `ORDER BY w`
    /// over a table joined twice. `GROUP BY` is input-first on the engine and does not use it.
    output_names: Vec<String>,
}

struct Resolver<'a> {
    next_id: u32,
    errors: Vec<ResolveError>,
    schema: Option<&'a Schema>,
    dialect: Dialect,
    /// Names introduced by `WITH` clauses; such a FROM reference is a CTE, not a table.
    cte_names: HashSet<String>,
    /// The output columns of each CTE whose projection is entirely named, so a reference to one
    /// is not mistaken for a name that only exists as an output alias. Absent for a CTE whose
    /// projection has an unnamed expression or a star, where claiming knowledge would be a guess.
    cte_columns: HashMap<String, Vec<(String, Type)>>,
}

impl Resolver<'_> {
    /// SQLite's implicit row-id pseudo-columns, valid on any ordinary table. `column` is
    /// already normalized (lower-cased).
    fn is_sqlite_rowid(&self, column: &str) -> bool {
        self.dialect == Dialect::Sqlite && matches!(column, "rowid" | "_rowid_" | "oid")
    }

    fn fresh_id(&mut self) -> SourceId {
        let id = SourceId(self.next_id);
        self.next_id += 1;
        id
    }

    fn resolve_query(&mut self, q: &mut Query, outer: &[Scope]) {
        for cte in &q.ctes {
            self.cte_names.insert(cte.name.normalized());
        }
        for cte in &mut q.ctes {
            self.resolve_relation(&mut cte.query, outer);
            self.learn_cte_columns(cte);
        }
        self.resolve_relation(&mut q.body, outer);
    }

    /// A resolved CTE's output columns, when every one of them is named.
    ///
    /// Without this, a name that comes from a CTE looks to `resolve_unqualified` like a name no
    /// source provides, so a same-named output alias outranks it and
    /// `where-references-select-alias` tells the user a working query cannot run. The CTE's body is
    /// resolved before the query that reads it, so the columns are already there to be read.
    fn learn_cte_columns(&mut self, cte: &crate::model::Cte) {
        if let Some(cols) = derived_columns(&cte.query) {
            self.cte_columns.insert(cte.name.normalized(), cols);
        }
    }

    fn resolve_relation(&mut self, rel: &mut Relation, outer: &[Scope]) {
        match rel {
            Relation::Stage(s) => self.resolve_stage(s, outer),
            Relation::SetOp(so) => {
                self.resolve_relation(&mut so.left, outer);
                self.resolve_relation(&mut so.right, outer);
                for k in &mut so.ordering {
                    self.resolve_expr(&mut k.expr, outer);
                }
            }
        }
    }

    fn resolve_stage(&mut self, stage: &mut Stage, outer: &[Scope]) {
        // A subquery's own `WITH`: register its names (so `FROM cte` isn't an unknown table)
        // and resolve the bodies against the enclosing scope, like the top-level CTEs.
        for cte in &stage.ctes {
            self.cte_names.insert(cte.name.normalized());
        }
        for cte in &mut stage.ctes {
            self.resolve_relation(&mut cte.query, outer);
            self.learn_cte_columns(cte);
        }

        let mut sources = Vec::new();
        if let Some(from) = &mut stage.from {
            self.collect_sources(from, outer, &mut sources);
        }
        let mut aliases = HashMap::new();
        for a in stage.projection.iter().filter_map(|p| p.alias.as_ref()) {
            *aliases.entry(a.normalized()).or_insert(0) += 1;
        }
        let merged = stage
            .from
            .as_ref()
            .map(|from| merged_columns(from, &sources))
            .unwrap_or_default();

        let mut scopes = outer.to_vec();
        scopes.push(Scope {
            sources,
            aliases,
            aliases_first: false,
            merged,
            output_names: Vec::new(),
        });
        // Only `ORDER BY` reads output names first (SQL's rule, and Postgres's: "if an ORDER BY
        // expression is a simple name that matches both an output column name and an input column
        // name, ORDER BY will interpret it as the output column name"). Everywhere else a source
        // column of the same name wins: `ON` and `WHERE` run before the projection exists, `GROUP
        // BY` prefers the input column, and the select list cannot see its own aliases at all —
        // `SELECT MIN(s) AS s FROM t` reads `t.s`. (A name that is *only* an alias still binds to
        // it — the `where-references-select-alias` rule reports that, and DuckDB allows it.)
        if let Some(from) = &mut stage.from {
            self.resolve_join_constraints(from, &scopes);
        }
        for e in &mut stage.filter {
            self.resolve_expr(e, &scopes);
        }
        if let Some(g) = &mut stage.grouping {
            for k in &mut g.keys {
                self.resolve_expr(k, &scopes);
            }
        }
        for e in &mut stage.having {
            self.resolve_expr(e, &scopes);
        }
        for p in &mut stage.projection {
            // `SELECT t0.a0 FROM t AS t0 (a0)` outputs a column named `a0`. Binding rewrites the
            // reference to the table's own column name, so the spelling the query exposed has to
            // survive as an alias, or the output contract changes under the user's feet.
            let exposed = match (&p.alias, &p.expr) {
                (None, Expr::Column(c)) => Some(c.name.clone()),
                _ => None,
            };
            // An item cannot read its own alias (`SUM(returns) AS returns` reads a source column
            // named `returns`, known or not), so that alias is out of reach while it resolves.
            let own = p.alias.as_ref().map(|a| a.normalized());
            if let Some(a) = &own {
                *alias_count(&mut scopes, a) -= 1;
            }
            self.resolve_expr(&mut p.expr, &scopes);
            if let Some(a) = &own {
                *alias_count(&mut scopes, a) += 1;
            }
            if let (Some(was), Expr::Column(c)) = (exposed, &p.expr) {
                if c.name.normalized() != was.normalized() {
                    p.alias = Some(was);
                }
            }
        }
        for w in &mut stage.windows {
            self.resolve_window(&mut w.spec, &scopes);
        }
        let scope = scopes.last_mut().expect("pushed above");
        scope.aliases_first = true;
        scope.output_names = stage
            .projection
            .iter()
            .filter_map(|p| match (&p.alias, &p.expr) {
                (None, Expr::Column(c)) => Some(c.name.normalized()),
                _ => None,
            })
            .collect();
        for k in &mut stage.ordering {
            self.resolve_expr(&mut k.expr, &scopes);
        }
        if let Distinct::On(exprs) = &mut stage.distinct {
            for e in exprs {
                self.resolve_expr(e, &scopes);
            }
        }
        if let Some(e) = &mut stage.limit {
            self.resolve_expr(e, &scopes);
        }
        if let Some(e) = &mut stage.offset {
            self.resolve_expr(e, &scopes);
        }
    }

    fn collect_sources(
        &mut self,
        from: &mut From,
        outer: &[Scope],
        sources: &mut Vec<SourceEntry>,
    ) {
        match from {
            From::Relation(rr) => match rr {
                RelationRef::BaseTable {
                    name,
                    alias,
                    alias_columns,
                    source_id,
                    binding,
                    span,
                } => {
                    let prior = *source_id;
                    let id = self.fresh_id();
                    *source_id = id;
                    let norm = name.name.normalized();
                    // A CTE reference arrives here as a base table. Its columns come from its own
                    // projection rather than from the schema, and knowing them is what keeps a
                    // CTE-sourced name from losing to a same-named output alias.
                    //
                    // Only where the reference carries **no** alias column list. With one
                    // (`FROM w AS c (dd, ss, vv)`) the columns stay unknown, which is what this
                    // path has always done, because the derived-table path drops an alias list
                    // rather than renaming through it: claiming the columns here and not there
                    // would resolve the two spellings of one query differently, and the
                    // equalizer proves them equal. That asymmetry is recorded in CF's backlog; it
                    // is not this fix's to make.
                    let known_cte = alias_columns
                        .is_empty()
                        .then(|| self.cte_columns.get(&norm).cloned())
                        .flatten();
                    let columns = match known_cte {
                        Some(cols) => Some(cols),
                        None => self.lookup_table_columns(&norm, name, *span, binding),
                    };
                    let renames = match &columns {
                        Some(cols) if alias_columns.len() > cols.len() => {
                            self.errors.push(ResolveError {
                                kind: ResolveErrorKind::UnknownColumn,
                                message: format!(
                                    "table `{}` has {} columns, but {} column aliases were given",
                                    name.name.text,
                                    cols.len(),
                                    alias_columns.len()
                                ),
                                location: span.start,
                                suggestion: None,
                                // Only reachable for a schema base table (its columns came from the
                                // schema); an over-long alias list there does not run.
                                proves_invalid: true,
                            });
                            HashMap::new()
                        }
                        Some(cols) => alias_columns
                            .iter()
                            .zip(cols)
                            .map(|(a, (real, _))| (a.normalized(), real.clone()))
                            .collect(),
                        None => HashMap::new(),
                    };
                    let visible = alias
                        .as_ref()
                        .map(|a| a.normalized())
                        .unwrap_or_else(|| norm.clone());
                    let opaque = self.cte_names.contains(&norm);
                    sources.push(SourceEntry {
                        id,
                        prior,
                        name: Some(visible),
                        columns,
                        renames,
                        opaque,
                    });
                }
                RelationRef::Derived {
                    subquery,
                    alias,
                    lateral,
                    source_id,
                } => {
                    let prior = *source_id;
                    let id = self.fresh_id();
                    *source_id = id;
                    let mut sub_outer = outer.to_vec();
                    if *lateral {
                        sub_outer.push(Scope {
                            sources: sources.clone(),
                            ..Default::default()
                        });
                    }
                    self.resolve_relation(subquery, &sub_outer);
                    sources.push(SourceEntry {
                        id,
                        prior,
                        name: Some(alias.normalized()),
                        // Enumerate the subquery's output columns so an *unqualified* reference to one
                        // resolves (and collides are flagged ambiguous). `None` when they can't all be
                        // named (`*` or an unaliased expression).
                        columns: derived_columns(subquery),
                        renames: HashMap::new(),
                        opaque: true,
                    });
                }
                RelationRef::TableFunction {
                    name,
                    args,
                    alias,
                    alias_columns,
                    source_id,
                    columns,
                } => {
                    *columns = table_function_columns(
                        name,
                        args.len(),
                        alias,
                        alias_columns,
                        self.dialect,
                    );
                    let prior = *source_id;
                    let id = self.fresh_id();
                    *source_id = id;
                    // Table-function args are implicitly LATERAL — resolve them against the
                    // siblings collected so far (plus the outer scope).
                    let mut arg_scopes = outer.to_vec();
                    arg_scopes.push(Scope {
                        sources: sources.clone(),
                        ..Default::default()
                    });
                    for arg in args.iter_mut() {
                        self.resolve_expr(arg, &arg_scopes);
                    }
                    let visible = alias
                        .as_ref()
                        .map(|a| a.normalized())
                        .unwrap_or_else(|| name.normalized());
                    sources.push(SourceEntry {
                        id,
                        prior,
                        name: Some(visible),
                        columns: columns
                            .as_ref()
                            .map(|c| c.iter().map(|n| (n.clone(), Type::Unknown)).collect()),
                        renames: HashMap::new(),
                        opaque: true,
                    });
                }
            },
            From::Join(j) => {
                self.collect_sources(&mut j.left, outer, sources);
                self.collect_sources(&mut j.right, outer, sources);
            }
        }
    }

    /// Resolve a base-table reference against the schema, filling its `binding`.
    /// Returns the column set for the source entry (`None` if the columns aren't known).
    fn lookup_table_columns(
        &mut self,
        norm: &str,
        name: &super::name::TableName,
        span: super::name::Span,
        binding: &mut Option<SourceBinding>,
    ) -> Option<Vec<(String, Type)>> {
        if self.cte_names.contains(norm) {
            return None; // a CTE reference, not a schema table
        }
        let schema = self.schema?;
        match schema.table_ref(name) {
            Some(table) => {
                let cols: Vec<(String, Type)> = table
                    .columns
                    .iter()
                    .map(|c| (c.name.normalized(), c.ty.clone()))
                    .collect();
                *binding = Some(SourceBinding {
                    columns: cols.clone(),
                });
                Some(cols)
            }
            // A schema the reader could only partly read cannot prove a table does not exist, so
            // the name is treated as one whose columns are unknown rather than as a mistake.
            None if schema.is_partial() => None,
            None => {
                let suggestion = closest(norm, schema.table_names());
                self.errors.push(ResolveError {
                    kind: ResolveErrorKind::UnknownTable,
                    proves_invalid: true,
                    message: format!("unknown table `{}`", name.name.text),
                    location: span.start,
                    suggestion,
                });
                None
            }
        }
    }

    fn resolve_join_constraints(&mut self, from: &mut From, scopes: &[Scope]) {
        if let From::Join(j) = from {
            self.resolve_join_constraints(&mut j.left, scopes);
            self.resolve_join_constraints(&mut j.right, scopes);
            if let JoinConstraint::On(e, _) = &mut j.constraint {
                self.resolve_expr(e, scopes);
            }
        }
    }

    fn resolve_window(&mut self, spec: &mut super::expr::WindowSpec, scopes: &[Scope]) {
        for e in &mut spec.partition_by {
            self.resolve_expr(e, scopes);
        }
        for k in &mut spec.order_by {
            self.resolve_expr(&mut k.expr, scopes);
        }
    }

    fn resolve_expr(&mut self, e: &mut Expr, scopes: &[Scope]) {
        match e {
            Expr::Column(c) => self.resolve_column(c, scopes),
            Expr::Binary { op, left, right } => {
                self.resolve_expr(left, scopes);
                self.resolve_expr(right, scopes);
                if is_comparison(*op) {
                    infer_comparison(left, right);
                }
            }
            Expr::Unary { expr, .. } => self.resolve_expr(expr, scopes),
            Expr::Tuple(items) => {
                for i in items {
                    self.resolve_expr(i, scopes);
                }
            }
            Expr::Cast { expr, ty, .. } => {
                self.resolve_expr(expr, scopes);
                set_placeholder_type(expr, ty);
            }
            Expr::Function {
                name,
                args,
                over,
                kind,
                ..
            } => {
                *kind = super::aggregates::kind(&name.normalized(), args.len(), self.dialect);
                for a in args {
                    self.resolve_expr(a, scopes);
                }
                if let Some(w) = over {
                    self.resolve_window(w, scopes);
                }
            }
            Expr::Case {
                operand,
                whens,
                else_branch,
                ..
            } => {
                if let Some(o) = operand {
                    self.resolve_expr(o, scopes);
                }
                for (cond, res) in whens {
                    self.resolve_expr(cond, scopes);
                    self.resolve_expr(res, scopes);
                }
                if let Some(e) = else_branch {
                    self.resolve_expr(e, scopes);
                }
            }
            Expr::InList { expr, list, .. } => {
                self.resolve_expr(expr, scopes);
                for item in list.iter_mut() {
                    self.resolve_expr(item, scopes);
                }
                if let Some(ty) = column_type(expr) {
                    for item in list.iter_mut() {
                        set_placeholder_type(item, &ty);
                    }
                }
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.resolve_expr(expr, scopes);
                self.resolve_expr(low, scopes);
                self.resolve_expr(high, scopes);
                if let Some(ty) = column_type(expr) {
                    set_placeholder_type(low, &ty);
                    set_placeholder_type(high, &ty);
                }
            }
            Expr::InSubquery { expr, subquery, .. } => {
                self.resolve_expr(expr, scopes);
                self.resolve_relation(subquery, scopes);
            }
            Expr::Exists { subquery, .. } => self.resolve_relation(subquery, scopes),
            Expr::ScalarSubquery(sub, _) => self.resolve_relation(sub, scopes),
            Expr::Literal(_)
            | Expr::Placeholder { .. }
            | Expr::Wildcard { .. }
            | Expr::Opaque { .. } => {}
        }
    }

    fn resolve_column(&mut self, col: &mut ColumnRef, scopes: &[Scope]) {
        // A column that already names its source keeps it. `normalize::run` re-resolves the tree
        // after rewriting it, and rewrites move expressions across scopes — `IN`→`EXISTS` moves an
        // outer expression inside a subquery, inlining a derived table splices its inner columns
        // into the outer query — so resolving by name again would bind such a reference to
        // whatever the innermost scope calls by that name, and a correlation over the same table
        // would be silently captured. The source is found by the id the reference was bound to,
        // in the numbering *before* this resolve, and rebound to that source's new id. A binding
        // whose source no longer exists (a pass replaced it) falls through to resolution by name,
        // as do refs a pass means to have bound and left unbound (`collapse_agg_over_union`).
        if let Some(Binding::Source { source, column }) = &col.binding {
            let (prior, column) = (*source, column.clone());
            let same = scopes.iter().rev().find_map(|scope| {
                let mut hits = scope.sources.iter().filter(|e| e.prior == prior);
                hits.next().filter(|_| hits.next().is_none())
            });
            if let Some(entry) = same {
                if let Some(ty) = entry
                    .columns
                    .as_ref()
                    .and_then(|cols| cols.iter().find(|(n, _)| *n == column))
                    .map(|(_, ty)| ty.clone())
                {
                    col.ty = Some(ty);
                }
                col.binding = Some(Binding::Source {
                    source: entry.id,
                    column,
                });
                return;
            }
        }
        let column = col.name.normalized();
        match col.qualifier.clone() {
            Some(q) => self.resolve_qualified(col, &q.normalized(), &column, scopes),
            None => self.resolve_unqualified(col, &column, scopes),
        }
    }

    fn resolve_qualified(&mut self, col: &mut ColumnRef, q: &str, column: &str, scopes: &[Scope]) {
        for scope in scopes.iter().rev() {
            let mut matches = scope
                .sources
                .iter()
                .filter(|s| s.name.as_deref() == Some(q));
            let Some(entry) = matches.next() else {
                continue;
            };
            if matches.next().is_some() {
                self.push(
                    col,
                    ResolveErrorKind::AmbiguousQualifier,
                    format!("ambiguous table reference `{q}`"),
                    None,
                    true,
                );
                return;
            }
            let column = self.through_alias_columns(col, entry, column);
            let column = column.as_str();
            match &entry.columns {
                Some(cols) if cols.iter().filter(|(n, _)| n == column).count() > 1 => {
                    self.push(
                        col,
                        ResolveErrorKind::AmbiguousColumn,
                        format!("ambiguous column `{column}` on `{q}`"),
                        None,
                        self.duplicate_is_decisive(),
                    );
                }
                Some(cols) => match cols.iter().find(|(n, _)| n == column) {
                    Some((_, ty)) => {
                        col.ty = Some(ty.clone());
                        col.binding = Some(Binding::Source {
                            source: entry.id,
                            column: column.to_string(),
                        });
                    }
                    None if self.is_sqlite_rowid(column) => {
                        // SQLite rowid pseudo-column: valid on this table, bind structurally.
                        col.binding = Some(Binding::Source {
                            source: entry.id,
                            column: column.to_string(),
                        });
                    }
                    None => {
                        let sugg = closest(column, cols.iter().map(|(n, _)| n.clone()).collect());
                        self.push(
                            col,
                            ResolveErrorKind::UnknownColumn,
                            format!("column `{column}` does not exist on `{q}`"),
                            sugg,
                            // `cols` is the engine's own column set only when the source is a
                            // schema base table; for a derived/VALUES/CTE source we modelled it.
                            !entry.opaque,
                        );
                    }
                },
                None => {
                    // Unknown-schema source (CTE/derived): bind structurally, no check.
                    col.binding = Some(Binding::Source {
                        source: entry.id,
                        column: column.to_string(),
                    });
                }
            }
            return;
        }
        // `q` names no source in any scope. Before calling that an unknown alias, consider that it
        // may be **struct field access** rather than a qualified column — `bbox.xmin` where `bbox`
        // is a STRUCT column, which is ordinary DuckDB and ordinary Snowflake/BigQuery too.
        //
        // Found by DD5c's corpus on Overture Maps' own published queries: 24 findings claiming a
        // working, documented query referenced a table that does not exist. A Validity finding is
        // the worst kind to get wrong — it tells someone their query is broken when it runs.
        if self.qualifier_may_be_a_field(q, scopes) {
            return;
        }
        self.push(
            col,
            ResolveErrorKind::UnknownQualifier,
            format!("unknown table or alias `{q}`"),
            None,
            true,
        );
    }

    /// The real column behind `column` when it is one of `entry`'s alias-column names, rewriting
    /// the reference to that spelling; otherwise `column` itself. Only an **unbound** reference is
    /// mapped: a bound one already carries the real name from an earlier resolve, and mapping it
    /// again would misread a permuting list (`t AS t0 (b, a)`) on the second pass.
    fn through_alias_columns(
        &self,
        col: &mut ColumnRef,
        entry: &SourceEntry,
        column: &str,
    ) -> String {
        match entry.renames.get(column) {
            Some(real) if col.binding.is_none() => {
                col.name = Name::new(real, true);
                real.clone()
            }
            _ => column.to_string(),
        }
    }

    /// Whether `q` could name a *column* rather than a source, making `q.x` field access.
    ///
    /// Two ways, both mirroring how this resolver already declines to check what it cannot see:
    /// `q` is itself a column in scope (`SELECT {x: 0} AS xy … WHERE xy.x`), or some source has
    /// unknown columns (a CTE, a derived table, `read_parquet(…)`) and so may carry one.
    fn qualifier_may_be_a_field(&self, q: &str, scopes: &[Scope]) -> bool {
        scopes.iter().any(|scope| {
            scope.sources.iter().any(|e| match &e.columns {
                Some(cols) => cols.iter().any(|(n, _)| n == q),
                // Unknown columns only excuse the qualifier when they are inherent. A base table
                // whose schema we were simply not given still knows its own name, so `x.id FROM
                // users u` stays the error it always was.
                None => e.opaque,
            })
        })
    }

    /// An unqualified column binds to the innermost scope that owns it, walking
    /// outward so correlated subqueries reach an enclosing query's columns (the
    /// qualified path already does this). Only the absence of the name from *every*
    /// scope is an error — mirroring `resolve_qualified`.
    fn resolve_unqualified(&mut self, col: &mut ColumnRef, column: &str, scopes: &[Scope]) {
        // The innermost scope that proved the name absent — used for the error's
        // suggestion if no enclosing scope owns it either.
        let mut absent_in: Option<&Scope> = None;
        for (depth, scope) in scopes.iter().rev().enumerate() {
            let aliased = depth == 0 && scope.aliases.get(column).is_some_and(|n| *n > 0);
            // Only a source *known* to carry the column outranks the alias where it does not come
            // first; with the sources' columns unknown, the alias is the one name known to exist.
            let provided = scope.sources.iter().any(|s| {
                s.renames.contains_key(column)
                    || s.columns
                        .as_ref()
                        .is_some_and(|cols| cols.iter().any(|(n, _)| n == column))
            });
            if aliased && (scope.aliases_first || !provided) {
                col.binding = Some(Binding::OutputAlias(column.to_string()));
                return;
            }
            if scope.sources.is_empty() {
                continue;
            }
            match self.try_bind_unqualified(col, column, scope) {
                BindOutcome::Bound | BindOutcome::Ambiguous | BindOutcome::Unprovable => return,
                BindOutcome::Absent => {
                    absent_in.get_or_insert(scope);
                }
            }
        }
        if let Some(scope) = absent_in {
            // An unqualified SQLite rowid is valid on any table; leave it unbound, no error.
            if self.is_sqlite_rowid(column) {
                return;
            }
            let candidates: Vec<String> = scope
                .sources
                .iter()
                .filter_map(|s| s.columns.as_ref())
                .flat_map(|cols| cols.iter().map(|(n, _)| n.clone()))
                .collect();
            if !candidates.is_empty() {
                let sugg = closest(column, candidates);
                // Decisive only if every source in scope is a schema base table. A modelled
                // derived/VALUES/CTE source here means the column set is ours, so a "missing"
                // unqualified column is our modelling gap, not a real error.
                let all_schema_backed = scope.sources.iter().all(|s| !s.opaque);
                self.push(
                    col,
                    ResolveErrorKind::UnknownColumn,
                    format!("column `{column}` does not exist"),
                    sugg,
                    all_schema_backed,
                );
            }
        }
    }

    /// Try to bind `column` within a single scope. `Absent` means every source here
    /// is known and none owns it (safe to try an enclosing scope); `Unprovable` means
    /// an unknown-schema source might own it (stop, but don't error).
    fn try_bind_unqualified(
        &mut self,
        col: &mut ColumnRef,
        column: &str,
        scope: &Scope,
    ) -> BindOutcome {
        // A derived table projecting the name twice (`SELECT a.sal, b.sal FROM ...`) makes any
        // reference to it ambiguous, whatever the other sources hold: an error on four engines, a
        // gap in our model on the two that bind the first (`duplicate_is_decisive`).
        if scope.sources.iter().any(|s| {
            let real = s.renames.get(column).map_or(column, String::as_str);
            s.columns
                .as_ref()
                .is_some_and(|cols| cols.iter().filter(|(n, _)| n == real).count() > 1)
        }) {
            self.push(
                col,
                ResolveErrorKind::AmbiguousColumn,
                format!("ambiguous column `{column}`"),
                None,
                self.duplicate_is_decisive(),
            );
            return BindOutcome::Ambiguous;
        }
        if scope.sources.len() == 1 {
            let s = &scope.sources[0];
            let column = self.through_alias_columns(col, s, column);
            let column = column.as_str();
            return match &s.columns {
                // Unknown-schema source (CTE/derived): bind structurally, no check.
                None => {
                    col.binding = Some(Binding::Source {
                        source: s.id,
                        column: column.to_string(),
                    });
                    BindOutcome::Bound
                }
                Some(cols) => match cols.iter().find(|(n, _)| n == column) {
                    Some((_, ty)) => {
                        col.ty = Some(ty.clone());
                        col.binding = Some(Binding::Source {
                            source: s.id,
                            column: column.to_string(),
                        });
                        BindOutcome::Bound
                    }
                    None => BindOutcome::Absent,
                },
            };
        }

        let has_unknown = scope.sources.iter().any(|s| s.columns.is_none());
        // An alias-column name is owned by the source that declared it, under its real name.
        let mut owners = scope.sources.iter().filter_map(|s| {
            let real = s.renames.get(column).map_or(column, String::as_str);
            s.columns
                .as_ref()?
                .iter()
                .find(|(n, _)| n == real)
                .map(|(_, ty)| (s, real, ty.clone()))
        });
        match (owners.next(), owners.next()) {
            (Some((s, _, ty)), None) => {
                let real = self.through_alias_columns(col, s, column);
                col.ty = Some(ty);
                col.binding = Some(Binding::Source {
                    source: s.id,
                    column: real,
                });
                BindOutcome::Bound
            }
            // A `USING`/`NATURAL` join merges its column into one — not ambiguous. Bind to the
            // first owner (they share the coalesced value and type).
            (Some((s, _, ty)), Some(_)) if scope.merged.contains(column) => {
                col.ty = Some(ty);
                col.binding = Some(Binding::Source {
                    source: s.id,
                    column: column.to_string(),
                });
                BindOutcome::Bound
            }
            // Ambiguous among the inputs, but `ORDER BY` names an output column of that name (a
            // table joined twice, one copy projected): the output column is what the engine sorts by.
            (Some(_), Some(_))
                if scope.output_names.iter().filter(|n| *n == column).count() == 1 =>
            {
                col.binding = Some(Binding::OutputAlias(column.to_string()));
                BindOutcome::Bound
            }
            (Some(_), Some(_)) => {
                self.push(
                    col,
                    ResolveErrorKind::AmbiguousColumn,
                    format!("ambiguous column `{column}`"),
                    None,
                    true,
                );
                BindOutcome::Ambiguous
            }
            // Sound: only "absent" (try an enclosing scope) when every source is known.
            (None, _) if has_unknown => BindOutcome::Unprovable,
            (None, _) => BindOutcome::Absent,
        }
    }

    /// Whether a name a derived source projects twice proves the query fails. Measured on all six
    /// (`varq-verify`'s `engine_scoped_names`): Postgres, MySQL, MariaDB and SQL Server refuse the
    /// reference, while SQLite and DuckDB bind it to the first column, so there the error is a gap
    /// in our model and the checker declines instead of calling the query unrunnable.
    fn duplicate_is_decisive(&self) -> bool {
        match self.dialect {
            Dialect::Sqlite | Dialect::Duckdb => false,
            Dialect::Postgres | Dialect::Mysql | Dialect::Mariadb | Dialect::Mssql => true,
        }
    }

    fn push(
        &mut self,
        col: &ColumnRef,
        kind: ResolveErrorKind,
        message: String,
        suggestion: Option<String>,
        proves_invalid: bool,
    ) {
        self.errors.push(ResolveError {
            kind,
            message,
            location: col.span.start,
            suggestion,
            proves_invalid,
        });
    }
}

/// The output columns of a derived table's (already-resolved) subquery — `(name, type)` per
/// projection item, so unqualified references to them resolve. `None` if any item can't be named
/// (a `*` wildcard, or an expression with no alias), leaving the source unenumerated so a caller
/// binds unqualified references structurally rather than reporting a spurious "absent".
/// The output columns of `generate_series` and `unnest` in FROM, where Postgres and DuckDB
/// (`varq-verify::table_function_columns`) name them one way; `None` elsewhere, and for any other
/// function, whose columns stay unknown. `generate_series` has one column; `unnest` one per array
/// on Postgres, and DuckDB takes one array. A column list names them. Without one, a lone column
/// is named after the alias on Postgres (`AS gs` is `gs` and only `gs`); DuckDB answers to the
/// alias and to the function's name, which one column name cannot say. Without an alias it is
/// the function's name on both.
fn table_function_columns(
    name: &Name,
    args: usize,
    alias: &Option<Name>,
    alias_columns: &[Name],
    dialect: Dialect,
) -> Option<Vec<String>> {
    let function = name.normalized();
    let width = match (function.as_str(), dialect) {
        ("generate_series", Dialect::Postgres | Dialect::Duckdb) => 1,
        ("unnest", Dialect::Postgres) => args,
        ("unnest", Dialect::Duckdb) if args == 1 => 1,
        _ => return None,
    };
    let names: Vec<String> = match (alias_columns, alias, dialect) {
        ([_, ..], _, _) => alias_columns.iter().map(Name::normalized).collect(),
        ([], Some(a), Dialect::Postgres) => vec![a.normalized()],
        ([], None, _) => vec![function],
        _ => return None,
    };
    (names.len() == width).then_some(names)
}

fn derived_columns(subquery: &Relation) -> Option<Vec<(String, Type)>> {
    match subquery {
        Relation::Stage(s) => {
            let mut cols = Vec::with_capacity(s.projection.len());
            for item in &s.projection {
                let name = match (&item.alias, &item.expr) {
                    (Some(a), _) => a.normalized(),
                    (None, Expr::Column(c)) => c.name.normalized(),
                    _ => return None,
                };
                let ty = match &item.expr {
                    Expr::Column(c) => c.ty.clone().unwrap_or(Type::Unknown),
                    _ => Type::Unknown,
                };
                cols.push((name, ty));
            }
            Some(cols)
        }
        // A set operation's output columns are those of its first branch.
        Relation::SetOp(so) => derived_columns(&so.left),
    }
}

/// Outcome of trying to bind an unqualified column within one scope.
enum BindOutcome {
    /// Bound to a source (a known column, or a structural bind to an unknown-schema source).
    Bound,
    /// Bound to nothing because the name is owned by ≥2 sources here; already reported.
    Ambiguous,
    /// Every source here is known and none owns the name — try an enclosing scope.
    Absent,
    /// An unknown-schema source here might own the name; stop without erroring.
    Unprovable,
}

/// Column names merged into a single output column by a `USING`/`NATURAL` join in this FROM
/// tree. An unqualified reference to one is the coalesced column, not an ambiguity.
fn merged_columns(from: &From, sources: &[SourceEntry]) -> HashSet<String> {
    let mut out = HashSet::new();
    collect_merged(from, sources, &mut out);
    out
}

fn collect_merged(from: &From, sources: &[SourceEntry], out: &mut HashSet<String>) {
    let From::Join(j) = from else {
        return;
    };
    collect_merged(&j.left, sources, out);
    collect_merged(&j.right, sources, out);
    match &j.constraint {
        JoinConstraint::Using(names) => out.extend(names.iter().map(|n| n.normalized())),
        // NATURAL merges every column common to the two sides (known columns only).
        JoinConstraint::Natural => {
            let left = columns_under(&j.left, sources);
            let right = columns_under(&j.right, sources);
            out.extend(left.intersection(&right).cloned());
        }
        _ => {}
    }
}

/// Normalized names of the known columns of every source under a FROM subtree.
fn columns_under(from: &From, sources: &[SourceEntry]) -> HashSet<String> {
    let mut ids = HashSet::new();
    source_ids_under(from, &mut ids);
    sources
        .iter()
        .filter(|s| ids.contains(&s.id))
        .filter_map(|s| s.columns.as_ref())
        .flat_map(|cols| cols.iter().map(|(n, _)| n.clone()))
        .collect()
}

fn source_ids_under(from: &From, out: &mut HashSet<SourceId>) {
    match from {
        From::Relation(
            RelationRef::BaseTable { source_id, .. }
            | RelationRef::Derived { source_id, .. }
            | RelationRef::TableFunction { source_id, .. },
        ) => {
            out.insert(*source_id);
        }
        From::Join(j) => {
            source_ids_under(&j.left, out);
            source_ids_under(&j.right, out);
        }
    }
}

// --- placeholder type inference (P2) --------------------------------------------
//
// A bind parameter takes the type of the typed operand directly beside it, so a
// schema-aware analysis (and later, advice) knows what the caller must bind. Local
// only: a bare resolved `Column` is the type anchor — no function/arithmetic results,
// no transitive propagation.

fn is_comparison(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq
    )
}

/// The type of `e` when it is a resolved column carrying one (`None` without a schema).
fn column_type(e: &Expr) -> Option<Type> {
    match e {
        Expr::Column(c) => c.ty.clone(),
        _ => None,
    }
}

/// Give an as-yet-untyped placeholder `e` the inferred type `ty`.
fn set_placeholder_type(e: &mut Expr, ty: &Type) {
    if let Expr::Placeholder { ty: slot, .. } = e {
        if slot.is_none() {
            *slot = Some(ty.clone());
        }
    }
}

/// `col = ?` / `? = col`: the placeholder side takes the column side's type.
fn infer_comparison(left: &mut Expr, right: &mut Expr) {
    if let Some(ty) = column_type(left) {
        set_placeholder_type(right, &ty);
    } else if let Some(ty) = column_type(right) {
        set_placeholder_type(left, &ty);
    }
}

/// The candidate closest to `target` by edit distance, within a small threshold.
fn closest(target: &str, candidates: Vec<String>) -> Option<String> {
    let target = target.to_lowercase();
    candidates
        .into_iter()
        .map(|c| {
            let d = levenshtein(&target, &c.to_lowercase());
            (d, c)
        })
        .filter(|(d, _)| *d > 0 && *d <= 2)
        .min_by_key(|(d, _)| *d)
        .map(|(_, c)| c)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}
