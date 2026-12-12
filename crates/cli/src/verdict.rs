//! How `sqlike diff` prints a verdict.

use owo_colors::{OwoColorize, Stream};
use varq_client::{Assumption, Confidence, EquivalenceVerdict, FacetVerdict, Overall};

pub(crate) fn print(v: &EquivalenceVerdict) {
    let label = match v.overall {
        Overall::Equivalent => "equivalent"
            .if_supports_color(Stream::Stdout, |t| t.green())
            .to_string(),
        Overall::EquivalentWithNotes => "equivalent (with notes)"
            .if_supports_color(Stream::Stdout, |t| t.yellow())
            .to_string(),
        Overall::Differs => "not equivalent"
            .if_supports_color(Stream::Stdout, |t| t.red())
            .to_string(),
        Overall::Undecided => "undecided"
            .if_supports_color(Stream::Stdout, |t| t.blue())
            .to_string(),
        Overall::NotComparable => "not comparable"
            .if_supports_color(Stream::Stdout, |t| t.red())
            .to_string(),
    };
    println!("{label}");
    // Neither query runs: the answer is the two reasons, and there is no facet vector worth
    // printing (every facet is Undecided).
    if let Some(r) = &v.reasons {
        println!("  A: {}", r.a);
        println!("  B: {}", r.b);
        return;
    }
    let f = &v.facets;
    print_facet("columns.arity", &f.columns.arity);
    print_facet("columns.names", &f.columns.names);
    print_facet("columns.types", &f.columns.types);
    print_facet("columns.position", &f.columns.position);
    print_facet("rows", &f.rows);
    print_facet("cardinality", &f.cardinality);
    print_facet("order", &f.order);
    if let Some(c) = v.confidence {
        let cl = match c {
            Confidence::Structural => "structural",
            Confidence::Empirical => "empirical",
            Confidence::Bounded => "bounded",
            Confidence::Formal => "formal",
        };
        println!("confidence: {cl}");
    }
    for a in &v.assumptions {
        println!("assuming: {}", premise(*a));
    }
}

fn print_facet(name: &str, f: &FacetVerdict) {
    // A counterexample database is multi-line, so it gets its own indented block instead of being
    // flattened into the parenthesis — the rows are the evidence and have to stay readable.
    if let FacetVerdict::Differ { detail, .. } = f {
        if detail.contains('\n') {
            println!("  {name}: differ");
            for line in detail.lines() {
                println!("    {}", line.trim_end());
            }
            return;
        }
    }
    let state = match f {
        FacetVerdict::Match { .. } => "match".to_string(),
        FacetVerdict::Differ { detail, .. } => format!("differ ({detail})"),
        FacetVerdict::Undecided { reason } => format!("undecided ({reason})"),
        FacetVerdict::NotApplicable => "n/a".to_string(),
    };
    println!("  {name}: {state}");
}

/// The fact a verdict rests on, as the sentence a person reads. The float one names no size for
/// the difference: none was measured, and a sum that cancels can lose its whole value.
fn premise(a: Assumption) -> &'static str {
    match a {
        Assumption::DefaultCollation => {
            "no column has a collation that overrides the database default"
        }
        Assumption::NoOverflow => "every value cast to an integer type fits in that type",
        Assumption::IsoDateText => "the text column holds dates written as YYYY-MM-DD",
        Assumption::ExactFloatSums => {
            "float sums are exact. The queries add the same values in a different grouping, \
             and a float sum rounds, so the totals can differ"
        }
    }
}
