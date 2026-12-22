//! Each function name some supported engine has, with the engines that have it, measured as
//! absences (VA2, `docs/phase-va2-foreign-functions.md`, by `crates/verify/tests/function_absences.rs`):
//! an engine is left off only when it says the function does not exist. The engine-support step
//! reads it to report a function the engine lacks, and the tokenizer to keep such a name visible.

use std::collections::BTreeMap;
use std::sync::OnceLock;

pub const BY_ENGINE: &str = include_str!("../data/functions_by_engine.txt");

/// The engines (`postgres`, `mysql`, `mariadb`, `sqlite`, `mssql`, `duckdb`) that have the function
/// `name` (lowercase), or `None` for a name no engine lists.
pub fn engines(name: &str) -> Option<&'static [&'static str]> {
    static MAP: OnceLock<BTreeMap<&str, Vec<&str>>> = OnceLock::new();
    MAP.get_or_init(|| {
        BY_ENGINE
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .map(|(n, e)| (n, e.split_whitespace().collect()))
            .collect()
    })
    .get(name)
    .map(Vec::as_slice)
}

/// Some engine has it and some engine lacks it: a call the engine-support step may report.
pub fn ported(name: &str) -> bool {
    engines(name).is_some_and(|on| (1..6).contains(&on.len()))
}
