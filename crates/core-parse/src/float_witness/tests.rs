use super::find;
use crate::Dialect;

fn row(a: &str, b: &str, ty: &str, dialect: Dialect) -> Option<String> {
    let schema = format!("CREATE TABLE t (id INT PRIMARY KEY, x {ty}, y {ty}, z {ty}, n INT);");
    find(a, b, &schema, dialect).map(|w| w.to_string())
}

fn double(a: &str, b: &str) -> Option<String> {
    row(a, b, "DOUBLE PRECISION", Dialect::Postgres)
}

const REGROUPED: (&str, &str) = (
    "SELECT id FROM t WHERE (x + y) + z = 0.6",
    "SELECT id FROM t WHERE x + (y + z) = 0.6",
);

/// The pairs of the doc's section 3. `verify/tests/float_witness.rs` runs each row on the engines.
#[test]
fn the_measured_pairs_get_a_row() {
    let found = |a, b| {
        let text = double(a, b).expect("a row");
        let (_, row) = text.split_once("t x1: ").expect("one row of t");
        row.replace(
            "\n  floating-point arithmetic rounds: the first query returns",
            ";",
        )
    };
    assert_eq!(
        found(REGROUPED.0, REGROUPED.1),
        "x=-1, y=0.6, z=1, id=0; one row (id=0), the second no row"
    );
    assert_eq!(
        found(
            "SELECT (x + y) + z AS s FROM t",
            "SELECT x + (y + z) AS s FROM t"
        ),
        "x=1e16, y=1, z=1; one row (s=10000000000000000), the second one row \
         (s=10000000000000002)"
    );
    assert_eq!(
        found(
            "SELECT id FROM t WHERE x + 1 > y + 1",
            "SELECT id FROM t WHERE x > y"
        ),
        "x=1e-16, y=0, id=0; no row, the second one row (id=0)"
    );
    assert_eq!(
        found("SELECT x + 1 + 2 AS s FROM t", "SELECT x + 3 AS s FROM t"),
        "x=1e16; one row (s=10000000000000002), the second one row (s=10000000000000004)"
    );
    assert_eq!(
        found(
            "SELECT id FROM t WHERE (x + y) - y = 0.5",
            "SELECT id FROM t WHERE x = 0.5"
        ),
        "x=0.5, y=0.2, id=0; no row, the second one row (id=0)"
    );
}

#[test]
fn a_pair_no_candidate_row_separates_gets_none() {
    for (a, b) in [
        (
            "SELECT id FROM t WHERE x * (y + z) > 1",
            "SELECT id FROM t WHERE x * y + x * z > 1",
        ),
        (
            "SELECT id FROM t WHERE x + 1 + 2 > 10",
            "SELECT id FROM t WHERE x + 3 > 10",
        ),
        // Equal in doubles too.
        ("SELECT x + y AS s FROM t", "SELECT y + x AS s FROM t"),
    ] {
        assert_eq!(double(a, b), None, "{a}");
    }
}

#[test]
fn every_dialects_measured_double_is_searched() {
    for (ty, dialect) in [
        ("DOUBLE", Dialect::Mysql),
        ("DOUBLE", Dialect::Mariadb),
        ("DOUBLE", Dialect::Duckdb),
        ("FLOAT", Dialect::Mssql),
        ("REAL", Dialect::Sqlite),
    ] {
        assert!(row(REGROUPED.0, REGROUPED.1, ty, dialect).is_some(), "{ty}");
    }
}

/// D2: a 4-byte column, an exact decimal, and SQLite's `DECIMAL`, which holds a whole value as an
/// integer.
#[test]
fn other_widths_and_exact_types_are_not_searched() {
    for (ty, dialect) in [
        ("REAL", Dialect::Postgres),
        ("FLOAT", Dialect::Mysql),
        ("FLOAT", Dialect::Duckdb),
        ("REAL", Dialect::Mssql),
        ("DOUBLE(10, 2)", Dialect::Mysql),
        ("NUMERIC(18, 2)", Dialect::Postgres),
        ("DECIMAL(18, 2)", Dialect::Sqlite),
    ] {
        assert_eq!(row(REGROUPED.0, REGROUPED.1, ty, dialect), None, "{ty}");
    }
}

/// An integer column with decimal literals is float arithmetic on SQLite only (FL1 D2).
#[test]
fn decimal_literals_are_doubles_on_sqlite_only() {
    let (a, b) = (
        "SELECT id FROM t WHERE (n + 0.1) + 0.3 = 1.4",
        "SELECT id FROM t WHERE n + (0.1 + 0.3) = 1.4",
    );
    let found = row(a, b, "REAL", Dialect::Sqlite).expect("a row");
    assert!(found.contains("t x1: n=1, id=0\n"), "{found}");
    assert_eq!(row(a, b, "DOUBLE PRECISION", Dialect::Postgres), None);
}

/// D3: anything but one filter and one named projection over one table.
#[test]
fn other_shapes_are_not_searched() {
    let a = "SELECT (x + y) + z AS s FROM t";
    for b in [
        "SELECT x + (y + z) FROM t",
        "SELECT DISTINCT x + (y + z) AS s FROM t",
        "SELECT x + (y + z) AS s FROM t ORDER BY 1",
        "SELECT x + (y + z) AS s FROM t LIMIT 1",
        "SELECT sum(x + (y + z)) AS s FROM t",
        "SELECT x + (y + z) AS s FROM t GROUP BY x, y, z",
        "SELECT t.x + (t.y + u.z) AS s FROM t JOIN t AS u ON t.id = u.id",
        "SELECT x + (y + z) / 1 AS s FROM t",
        "SELECT abs(x + (y + z)) AS s FROM t",
        "SELECT x + (y + z) AS s FROM t WHERE x IS NOT NULL",
        "SELECT x + (y + z) AS other FROM t",
    ] {
        assert_eq!(double(a, b), None, "{b}");
    }
}

/// `rows` is read by output name, so two projections in another order are the same row.
#[test]
fn outputs_are_matched_by_name() {
    assert_eq!(
        double(
            "SELECT x AS a, y AS b FROM t",
            "SELECT y AS b, x AS a FROM t"
        ),
        None
    );
}

/// D4: more columns or literals than the search reads.
#[test]
fn a_pair_reading_too_much_is_not_searched() {
    let schema = "CREATE TABLE t (a DOUBLE PRECISION, b DOUBLE PRECISION, c DOUBLE PRECISION, \
                  d DOUBLE PRECISION, e DOUBLE PRECISION);";
    assert_eq!(
        find(
            "SELECT ((a + b) + c) + d + e AS s FROM t",
            "SELECT a + (b + (c + d)) + e AS s FROM t",
            schema,
            Dialect::Postgres
        ),
        None
    );
    assert_eq!(
        double(
            "SELECT x + 1 + 2 + 4 + 5 + 6 AS s FROM t",
            "SELECT x + 18 AS s FROM t"
        ),
        None
    );
}

/// A found row decides an undecided `rows` and nothing else.
#[test]
fn refine_turns_only_an_undecided_rows_into_a_difference() {
    use super::refine;
    use crate::equivalence::{
        ColumnFacets, Confidence, EquivalenceVerdict, FacetVerdict, Overall, PropertyReport,
    };
    let verdict = |rows: FacetVerdict| {
        let m = || FacetVerdict::matched(Confidence::Structural);
        EquivalenceVerdict::from_facets(PropertyReport {
            columns: ColumnFacets {
                arity: m(),
                names: m(),
                types: m(),
                position: m(),
            },
            rows,
            cardinality: m(),
            order: FacetVerdict::NotApplicable,
        })
    };
    let schema = "CREATE TABLE t (id INT, x DOUBLE PRECISION, y DOUBLE PRECISION, \
                  z DOUBLE PRECISION);";
    let run = |v: EquivalenceVerdict, schema| {
        refine(v, REGROUPED.0, REGROUPED.1, schema, Dialect::Postgres)
    };
    let undecided = || {
        verdict(FacetVerdict::Undecided {
            reason: "open".into(),
        })
    };
    assert_eq!(run(undecided(), Some(schema)).overall, Overall::Differs);
    assert_eq!(run(undecided(), None), undecided(), "no schema, no types");
    let matched = verdict(FacetVerdict::matched(Confidence::Bounded));
    assert_eq!(run(matched.clone(), Some(schema)), matched);
}

/// D4's ceiling: four double columns and four literals, every row tried.
#[test]
fn the_largest_search_ends() {
    let schema = "CREATE TABLE t (a DOUBLE PRECISION, b DOUBLE PRECISION, c DOUBLE PRECISION, \
                  d DOUBLE PRECISION);";
    let found = find(
        "SELECT a + b + c + d AS s FROM t WHERE a > 0.25 AND b > 0.35 AND c > 0.45 AND d > 0.55",
        "SELECT a + b + c + d AS s FROM t WHERE a > 0.25 AND b > 0.35 AND c > 0.45 AND d > 0.55",
        schema,
        Dialect::Postgres,
    );
    assert_eq!(found, None);
}
