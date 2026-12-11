//! The row of the order that holds (OS1, `docs/phase-os1-order-split.md`).
//!
//! The server saw stand-ins for the integers and returned a row for each order they can stand
//! in. After detokenizing, each case lists the user's own values, so the case that holds is the
//! one whose values ascend. This runs wherever those values are readable.

use crate::equivalence::{EquivalenceVerdict, FacetVerdict, OrderCase};

/// `verdict` with the row of the case that holds for the user's values in place of the sentence
/// that names none. Unchanged when no case reads as ascending integers.
pub fn resolve(mut verdict: EquivalenceVerdict) -> EquivalenceVerdict {
    if let FacetVerdict::Differ { detail, cases, .. } = &mut verdict.facets.rows {
        if let Some(at) = cases.iter().position(holds) {
            *detail = cases.swap_remove(at).detail;
            cases.clear();
        }
    }
    verdict
}

/// [`resolve`] on a verdict's JSON, for the web client, which holds it as text.
pub fn resolve_json(verdict: &str) -> Result<String, serde_json::Error> {
    Ok(resolve(serde_json::from_str(verdict)?).to_json())
}

fn holds(case: &OrderCase) -> bool {
    let values: Option<Vec<i128>> = case.ascending.iter().map(|v| v.parse().ok()).collect();
    values.is_some_and(|v| v.windows(2).all(|w| w[0] < w[1]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::equivalence::{ColumnFacets, Confidence, PropertyReport};

    fn verdict(orders: &[&[&str]]) -> EquivalenceVerdict {
        let m = || FacetVerdict::matched(Confidence::Structural);
        let rows = FacetVerdict::Differ {
            detail: "no row".into(),
            by: Confidence::Bounded,
            assuming: None,
            cases: orders
                .iter()
                .map(|order| OrderCase {
                    ascending: order.iter().map(|v| v.to_string()).collect(),
                    detail: order.join("<"),
                })
                .collect(),
        };
        EquivalenceVerdict::from_facets(PropertyReport {
            columns: ColumnFacets {
                arity: m(),
                names: m(),
                types: m(),
                position: m(),
            },
            rows,
            cardinality: m(),
            order: m(),
        })
    }

    fn row(v: EquivalenceVerdict) -> (String, usize) {
        match resolve(v).facets.rows {
            FacetVerdict::Differ { detail, cases, .. } => (detail, cases.len()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_case_whose_values_ascend_is_the_row() {
        let v = verdict(&[&["6", "5"], &["5", "6"]]);
        assert_eq!(row(v), ("5<6".to_string(), 0));
        // Compared as numbers: as text, "10" sorts before "9".
        let v = verdict(&[&["10", "9", "-3"], &["-3", "9", "10"]]);
        assert_eq!(row(v), ("-3<9<10".to_string(), 0));
    }

    /// A value that does not read as an integer, or two equal ones: no case is known to hold, so
    /// the sentence stays.
    #[test]
    fn without_a_case_that_holds_the_sentence_stays() {
        let v = verdict(&[&["6", "five"], &["five", "6"]]);
        assert_eq!(row(v), ("no row".to_string(), 2));
        let v = verdict(&[&["5", "5"]]);
        assert_eq!(row(v), ("no row".to_string(), 1));
    }
}
