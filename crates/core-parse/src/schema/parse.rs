//! DDL → [`Schema`]. Reads `CREATE TABLE` (columns, constraints), the keys a later `ALTER TABLE`
//! adds, `CREATE INDEX`, and the types `CREATE TYPE` and `CREATE DOMAIN` declare, via sqlparser;
//! ignores any other statement.

use thiserror::Error;

use crate::dialect::Dialect;
use crate::model::name::{Name, TableName};
use crate::parser::{self, ast};

use super::keys::{self, index_column_name};
use super::types::Declared;
use super::{Column, ForeignKey, Index, Schema, Table};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SchemaError {
    #[error("could not parse schema DDL: {0}")]
    Parse(String),
}

pub(super) fn from_ddl(sql: &str, dialect: Dialect) -> Result<Schema, SchemaError> {
    let mut partial = false;
    let statements = match parser::parse(sql, dialect) {
        Ok(statements) => statements,
        // A real schema file is not only `CREATE TABLE`: a `pg_dump` carries `SET`, `COMMENT ON`,
        // `GRANT`, a `DO` block, a trigger. Parsing the file as one unit meant the first statement
        // the grammar could not read discarded **every** table with it, and the caller analyzed
        // schema-less with one medium finding to explain it. Statement by statement, what cannot be
        // read is skipped and the tables around it survive.
        Err(whole_file) => match statement_by_statement(sql, dialect) {
            Some((statements, lost_a_table)) => {
                partial = lost_a_table;
                statements
            }
            None => return Err(SchemaError::Parse(whole_file.to_string())),
        },
    };
    let mut schema = Schema::default();
    let declared = Declared::read(&statements, dialect);

    // Tables first, then what attaches to them: `ALTER TABLE` and indexes.
    for stmt in &statements {
        if let ast::Statement::CreateTable(ct) = stmt {
            schema.insert(build_table(ct, dialect, &declared));
        }
    }
    for stmt in &statements {
        if let ast::Statement::AlterTable(at) = stmt {
            super::alter::apply(&mut schema, at);
        }
    }
    for stmt in &statements {
        if let ast::Statement::CreateIndex(ci) = stmt {
            apply_index(&mut schema, ci);
        }
    }
    if partial {
        schema.mark_partial();
    }
    Ok(schema)
}

/// The statements of `sql` that parse, cut on T-SQL batch separators and then on the semicolons the
/// splitter can find, with a flag for whether a statement that was going to define a table was lost.
///
/// `None` when nothing parses, so a caller that passed something which is not DDL at all still gets
/// the parse error it would have got before, rather than a silent empty schema.
fn statement_by_statement(sql: &str, dialect: Dialect) -> Option<(Vec<ast::Statement>, bool)> {
    let (mut out, mut lost_a_table) = (Vec::new(), false);
    for piece in statements(sql) {
        match parser::parse(&piece, dialect) {
            Ok(statements) => out.extend(statements),
            Err(_) => lost_a_table |= looks_like_create_table(&piece),
        }
    }
    (!out.is_empty()).then_some((out, lost_a_table))
}

/// The statements of `sql`, cut on T-SQL batch separators and then on semicolons, blank ones
/// dropped. The tokenizer reads a schema file with the same cuts, so both skip the same statements.
pub(crate) fn statements(sql: &str) -> impl Iterator<Item = String> + '_ {
    split_batches(sql)
        .into_iter()
        .flat_map(split_semicolons)
        .filter(|piece| !piece.trim().is_empty())
}

/// The batches of `sql`, split on T-SQL's bare `GO` line and on psql meta-commands (`\restrict`).
///
/// Neither is a statement and neither carries a semicolon, so to a splitter that only knows `;` the
/// line is glued to the `CREATE TABLE` under it and both are lost together. `GO` cost 11 of the 102
/// tables in the corpus's SQL Server port, one per file, on top of the 14 the grammar genuinely
/// cannot read; `\restrict` cost the first table of a dump.
fn split_batches(sql: &str) -> Vec<&str> {
    let (mut out, mut start, mut at) = (Vec::new(), 0usize, 0usize);
    for line in sql.split_inclusive('\n') {
        let line_text = line.trim();
        if line_text.eq_ignore_ascii_case("GO") || line_text.starts_with('\\') {
            out.push(&sql[start..at]);
            start = at + line.len();
        }
        at += line.len();
    }
    out.push(&sql[start..]);
    out
}

/// Whether a statement the grammar could not read was going to define a table.
///
/// This is what decides whether the schema is *incomplete* or merely *lossy*. A `GRANT`, a
/// `COMMENT ON` or a `DO` block that does not parse costs nothing the analysis reads, and the table
/// list is still whole, so `unknown-table` keeps working. A `CREATE TABLE` that does not parse means
/// a table the user has is missing from the schema, and claiming it does not exist would be a
/// false accusation. Every real schema file has some of the first kind.
pub(crate) fn looks_like_create_table(piece: &str) -> bool {
    let head: String = piece
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("--"))
        .take(1)
        .collect::<String>()
        .to_uppercase();
    head.starts_with("CREATE") && head.contains("TABLE")
}

/// Split on the semicolons outside a string, a dollar-quoted body or a line comment. Deliberately
/// small: it only has to find statement ends well enough that each piece parses on its own, and a
/// piece it gets wrong is skipped rather than believed.
fn split_semicolons(sql: &str) -> Vec<String> {
    let (mut out, mut cur) = (Vec::new(), String::new());
    let (mut quote, mut dollar, mut comment) = (None::<char>, false, false);
    let bytes: Vec<char> = sql.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        let next = bytes.get(i + 1).copied();
        if comment {
            if c == '\n' {
                comment = false;
            }
        } else if let Some(q) = quote {
            if c == q {
                quote = None;
            }
        } else if dollar {
            if c == '$' && next == Some('$') {
                dollar = false;
                cur.push(c);
                i += 1;
                cur.push('$');
                i += 1;
                continue;
            }
        } else if c == '-' && next == Some('-') {
            comment = true;
        } else if c == '\'' || c == '"' || c == '`' {
            quote = Some(c);
        } else if c == '$' && next == Some('$') {
            dollar = true;
            cur.push(c);
            i += 1;
            cur.push('$');
            i += 1;
            continue;
        } else if c == ';' {
            out.push(std::mem::take(&mut cur));
            i += 1;
            continue;
        }
        cur.push(c);
        i += 1;
    }
    out.push(cur);
    out
}

fn build_table(ct: &ast::CreateTable, dialect: Dialect, declared: &Declared) -> Table {
    let mut columns = Vec::new();
    let mut primary_key = Vec::new();
    let mut foreign_keys = Vec::new();

    for col in &ct.columns {
        let col_name = Name::from_ident(&col.name);
        let mut nullable = true;
        let mut unique = false;
        for opt in &col.options {
            match &opt.option {
                ast::ColumnOption::NotNull => nullable = false,
                ast::ColumnOption::Null => nullable = true,
                ast::ColumnOption::Unique(_) => unique = true,
                ast::ColumnOption::PrimaryKey(_) => {
                    unique = true;
                    primary_key.push(col_name.normalized());
                }
                ast::ColumnOption::ForeignKey(fk) => foreign_keys.push(ForeignKey {
                    columns: vec![col_name.normalized()],
                    ref_table: TableName::from_object_name(&fk.foreign_table)
                        .name
                        .normalized(),
                    ref_columns: fk.referred_columns.iter().map(norm_ident).collect(),
                }),
                _ => {}
            }
        }
        columns.push(Column {
            name: col_name,
            ty: declared.column_type(&col.data_type, dialect),
            nullable,
            unique,
            unknown_type: declared.is_unknown(&col.data_type, dialect),
            double: is_double(&col.data_type, dialect),
        });
    }

    let mut table = Table {
        name: TableName::from_object_name(&ct.name),
        columns,
        primary_key,
        indexes: Vec::new(),
        foreign_keys,
    };
    for c in &ct.constraints {
        add_constraint(&mut table, c);
    }
    let rejects_null = keys::primary_key_rejects_null(dialect, ct, &table.primary_key);
    mark_primary_key(&mut table, rejects_null);
    table
}

/// A key or foreign key declared beside the columns, in `CREATE TABLE` or by a later `ALTER TABLE`.
pub(super) fn add_constraint(table: &mut Table, c: &ast::TableConstraint) {
    match c {
        ast::TableConstraint::PrimaryKey(pk) => {
            table
                .primary_key
                .extend(pk.columns.iter().filter_map(index_column_name));
        }
        // `Column::unique` says the column alone is a key. A key over several columns is
        // not that (each may repeat), so it is kept whole, as the unique index every engine
        // backs it with.
        ast::TableConstraint::Unique(u) => {
            let cols: Vec<String> = u.columns.iter().filter_map(index_column_name).collect();
            let key = keys::is_key(true, &u.columns, None);
            match cols.as_slice() {
                [one] if key => mark_unique(&mut table.columns, one),
                _ => table.indexes.push(Index {
                    name: None,
                    columns: cols,
                    include: Vec::new(),
                    unique: true,
                    key,
                }),
            }
        }
        ast::TableConstraint::ForeignKey(fk) => table.foreign_keys.push(ForeignKey {
            columns: fk.columns.iter().map(norm_ident).collect(),
            ref_table: TableName::from_object_name(&fk.foreign_table)
                .name
                .normalized(),
            ref_columns: fk.referred_columns.iter().map(norm_ident).collect(),
        }),
        _ => {}
    }
}

/// The key is unique as a whole, so a column of it is a key on its own only when it is the whole
/// key.
pub(super) fn mark_primary_key(table: &mut Table, rejects_null: bool) {
    let whole = table.primary_key.len() == 1;
    for pk in &table.primary_key {
        if let Some(c) = table
            .columns
            .iter_mut()
            .find(|c| &c.name.normalized() == pk)
        {
            c.nullable &= !rejects_null;
            c.unique |= whole;
        }
    }
}

fn apply_index(schema: &mut Schema, ci: &ast::CreateIndex) {
    let table_name = TableName::from_object_name(&ci.table_name).name;
    let columns: Vec<String> = ci.columns.iter().filter_map(index_column_name).collect();
    let index = Index {
        name: ci.name.as_ref().map(crate::model::name::object_name_last),
        columns,
        include: ci.include.iter().map(norm_ident).collect(),
        unique: ci.unique,
        key: keys::is_key(ci.unique, &ci.columns, ci.predicate.as_ref()),
    };
    if let Some(t) = schema.table_mut(&table_name) {
        t.indexes.push(index);
    }
}

fn mark_unique(columns: &mut [Column], normalized: &str) {
    if let Some(c) = columns
        .iter_mut()
        .find(|c| c.name.normalized() == normalized)
    {
        c.unique = true;
    }
}

fn norm_ident(ident: &ast::Ident) -> String {
    Name::from_ident(ident).normalized()
}

/// Whether a column of this type is an 8-byte float. Only spellings measured on the dialect, or
/// that name the width outright: `REAL` and a bare `FLOAT` are 8 bytes on some engines and 4 on
/// others, and MySQL's `DOUBLE(m, d)` rounds to `d` places.
fn is_double(ty: &ast::DataType, dialect: Dialect) -> bool {
    use ast::{DataType, ExactNumberInfo};
    match ty {
        DataType::DoublePrecision | DataType::Float8 | DataType::Double(ExactNumberInfo::None) => {
            true
        }
        DataType::Real => dialect == Dialect::Sqlite,
        DataType::Float(ExactNumberInfo::None) => {
            matches!(dialect, Dialect::Sqlite | Dialect::Mssql)
        }
        _ => false,
    }
}

#[cfg(test)]
mod reader_tests {
    use super::*;
    use crate::model::ty::Type;

    /// A psql meta-command ends at its line, with no semicolon. Read as the start of the next
    /// statement, `\restrict` took the first table of a dump with it.
    #[test]
    fn a_meta_command_line_does_not_take_the_next_table_with_it() {
        let ddl = "\\restrict k3y\nCREATE TABLE t (a int);\n\\unrestrict k3y\n";
        let schema = Schema::from_ddl(ddl).expect("reads");
        assert!(schema.table(&Name::new("t", false)).is_some());
        assert!(!schema.is_partial());
    }

    /// A real schema file is not only `CREATE TABLE`, and the statements around them must not take
    /// the tables down with them. This is the `pg_dump` shape: comments, a `SET`, a `DO` block.
    #[test]
    fn a_statement_the_grammar_cannot_read_costs_only_itself() {
        let ddl = "\
            SET client_min_messages = warning;\n\
            DO $$ BEGIN PERFORM 1; END $$;\n\
            CREATE TABLE users (id int PRIMARY KEY, email text);\n\
            COMMENT ON TABLE users IS 'people';\n\
            CREATE INDEX ix_users__email ON users (email);\n";
        let schema = from_ddl(ddl, Dialect::Postgres).expect("the tables survive");
        let t = schema
            .table(&Name::new("users", false))
            .expect("the table around the unreadable statements");
        assert_eq!(t.columns.len(), 2);
        assert!(
            !schema.is_partial(),
            "nothing that defines a table was lost, so absence is still evidence"
        );
    }

    /// When a `CREATE TABLE` itself cannot be read, the schema is missing a table the user has, and
    /// the resolver must not call that table unknown.
    #[test]
    fn an_unreadable_create_table_makes_the_schema_partial() {
        let ddl = "\
            CREATE TABLE ok (id int PRIMARY KEY);\n\
            CREATE TABLE odd (id int, total AS (1 + 2) PERSISTED);\n";
        let schema = from_ddl(ddl, Dialect::Postgres).expect("the readable table survives");
        assert!(schema.table(&Name::new("ok", false)).is_some());
        assert!(
            schema.table(&Name::new("odd", false)).is_none(),
            "it could not be read"
        );
        assert!(schema.is_partial(), "so the schema knows it is incomplete");
    }

    /// T-SQL ends a batch with a bare `GO` and no semicolon. Splitting on `;` alone glued the
    /// preamble to the table under it and lost both, one table per file.
    #[test]
    fn a_go_batch_separator_does_not_swallow_the_table_under_it() {
        let ddl = "\
            SET QUOTED_IDENTIFIER ON;\n\
            GO\n\
            \n\
            CREATE TABLE cards (card_id bigint PRIMARY KEY, customer_id bigint NOT NULL);\n";
        let schema = from_ddl(ddl, Dialect::Mssql).expect("the table after the GO");
        assert!(schema.table(&Name::new("cards", false)).is_some());
    }

    /// T-SQL's computed column declares no data type. The parser used to take `AS` as a custom
    /// type name and hand the expression to the type-modifier list, which cost the SQL Server port
    /// 15 of its 102 tables (PG1e).
    #[test]
    fn a_tsql_computed_column_is_a_column_without_a_type() {
        let ddl = "CREATE TABLE invoices (invoice_id bigint PRIMARY KEY, \
                   subtotal numeric(20,4) NOT NULL, tax numeric(20,4) NOT NULL, \
                   total AS (subtotal + tax) PERSISTED);";
        let schema = from_ddl(ddl, Dialect::Mssql).expect("the table reads");
        assert!(!schema.is_partial(), "nothing was skipped");
        let t = schema
            .table(&Name::new("invoices", false))
            .expect("the table");
        assert_eq!(t.columns.len(), 4);
        let total = t
            .columns
            .iter()
            .find(|c| c.name.normalized() == "total")
            .expect("the computed column");
        assert_eq!(total.ty, Type::Unknown, "it declares no type");
    }

    /// The worse half of the same gap, and the reason `PERSISTED` is left off here. An expression
    /// of nothing but words and numbers satisfied the type-modifier list, so the column arrived
    /// with a **type** of `AS(CASE, WHEN, VALID_TO, IS, NULL, THEN, 1, ELSE, 0, END)`, the schema
    /// looked complete, and nobody was told anything.
    #[test]
    fn a_computed_column_is_not_a_column_typed_after_its_own_keywords() {
        let ddl = "CREATE TABLE accounts_history (history_id bigint PRIMARY KEY, \
                   valid_to datetime2, \
                   is_current AS (CASE WHEN valid_to IS NULL THEN 1 ELSE 0 END));";
        let schema = from_ddl(ddl, Dialect::Mssql).expect("the table reads");
        let t = schema
            .table(&Name::new("accounts_history", false))
            .expect("the table");
        let c = t
            .columns
            .iter()
            .find(|c| c.name.normalized() == "is_current")
            .expect("the computed column");
        assert_eq!(c.ty, Type::Unknown);
    }

    /// Something that is not DDL at all still fails, rather than yielding an empty schema that
    /// silently explains nothing.
    #[test]
    fn a_file_with_nothing_readable_is_still_an_error() {
        assert!(from_ddl("not sql at all;", Dialect::Postgres).is_err());
    }
}
