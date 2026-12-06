# @sqlike/cli

Command-line client for [sqlike](https://sqlike.com). It checks a SQL query for errors and
anti-patterns, suggests rewrites and indexes, and checks that two queries return the same results.
It supports Postgres, MySQL, MariaDB, SQLite, SQL Server and DuckDB.

This package is a remote client. It tokenizes your SQL on your machine, which replaces identifiers
and literals with placeholders, and sends only the tokenized query to the sqlike API. There is no
analysis engine in it.

## Use it

```sh
# analyze a query
npx @sqlike/cli check query.sql

# or install it
npm i -g @sqlike/cli
brew install orifisher2/sqlike/sqlike

# from stdin, machine-readable
echo 'SELECT * FROM users WHERE id IN (SELECT uid FROM bans)' \
  | sqlike check - --json

# check that a rewrite is equivalent
sqlike diff before.sql after.sql --schema schema.sql
```

`check` takes one or more files, or `-` for stdin. `diff` takes two files.

Both commands accept:

- `--dialect`: `postgres` (the default), `mysql`, `mariadb`, `sqlite`, `mssql` or `duckdb`.
- `--schema <ddl-file>`: the `CREATE TABLE` and `CREATE INDEX` statements, for column and type
  checks.
- `--key <api-key>`: an API key, for higher rate limits. The `SQLIKE_API_KEY` environment variable
  does the same and stays out of your shell history.

`check` also accepts:

- `--stats <json-file>`: row counts per table, for example `{"orders": 2000000}`. Severity and
  index advice then follow table size.
- `--explain <file>`: the query's `EXPLAIN` output. Index findings are then confirmed or dismissed
  by what the planner did. `sqlike check --help` lists the format for each database.
- `--fail-on never|warn|block`: the lowest result that fails the command. The default is `block`.
- `--json`: the report as JSON.

`diff` also accepts:

- `--columns by-name`: for code that reads columns by name. A moved column is then a note. By
  default columns are compared in order, so a moved column is a difference.
- `--ignore order`: for code that does not depend on the order of the rows.
- `--fail-on names,position,order`: exit with `1` when the queries differ only in one of these.

Exit codes: `0` clean or equivalent, `1` a warning (with `--fail-on warn`) or differs, `2` a
blocking finding or undecided, `3` the check could not run or the two queries cannot be compared,
`4` usage error.

### Privacy

A query is tokenized before it leaves your machine. So are the schema, the plan and the table
names in the row counts. A query that does not parse is reported on your machine and nothing is
sent. A query that holds text the tokenizer cannot replace is not sent. `check` sends it as typed
only if you pass `--allow-raw`.

## How it ships

The CLI is a native binary. Each platform's binary is published as its own optional-dependency
package (`@sqlike/cli-linux-x64`, `@sqlike/cli-darwin-arm64`, and so on), so npm installs only the
one matching your OS and CPU. No install scripts run, so it works with `--ignore-scripts`.
Supported: Linux x64 and arm64, macOS x64 and arm64, Windows x64.

## License

Apache-2.0. See the `LICENSE` file in the package.
