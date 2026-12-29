//! Running a query: scan, filter, project, one row at a time.
//
// Author: David M. Anderson
// Built with AI assistance (Claude, Anthropic)

use std::fs::File;

use slpc::toml_edit::DocumentMut;
use slpc::Limits;

use crate::ast::{Path, Predicate, Projection, Query, Segment, Select};
use crate::error::{Error, Result};
use crate::eval::{self, Truth};
use crate::notice::Tally;
use crate::scan::Walker;
use crate::value::Value;

/// Knobs for a run.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Options {
    /// How much of a flyleaf member to read before giving up on the file.
    /// A container over the bound is skipped, not failed.
    pub limits: Limits,
}

/// One result row.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// The container's path relative to the `from` root, whether or not the
    /// query projected it.
    pub path: String,
    /// The projected cells, in column order.
    pub cells: Vec<Cell>,
}

/// One cell of a row.
#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    /// The column name.
    pub column: String,
    /// The value, or `None` when the row has no such key.
    pub value: Option<Value>,
}

/// Whether a condition holds for one flyleaf document, with `path` standing
/// for `@path`. With no file to validate, `@verdict` is absent. The tally
/// records any comparison that crossed types.
#[must_use]
pub fn evaluate(predicate: &Predicate, flyleaf: &DocumentMut, path: &str) -> (Truth, Tally) {
    let flyleaf = Value::from_item(flyleaf.as_item()).unwrap_or(Value::Table(Vec::new()));
    let row = eval::Row {
        flyleaf: &flyleaf,
        path,
        verdict: None,
    };
    let mut tally = Tally::default();
    let truth = eval::decide(predicate, &row, &mut tally);
    (truth, tally)
}

/// Run a query with default options.
///
/// Fails only when the `from` root cannot be scanned at all. Everything after
/// that is a row or a notice.
pub fn execute(query: &Query) -> Result<Results> {
    execute_with(query, Options::default())
}

/// Run a query.
pub fn execute_with(query: &Query, options: Options) -> Result<Results> {
    let walker =
        Walker::open(&query.from.root, query.from.recursive).map_err(|source| Error::Source {
            root: query.from.root.clone(),
            source,
        })?;
    Ok(Results {
        query: query.clone(),
        options,
        walker,
        tally: Tally::default(),
        yielded: 0,
    })
}

/// The rows of a running query, produced as the scan reaches them.
///
/// Dropping it stops the scan. Once it is exhausted, [`Results::tally`] holds
/// what the scan skipped and which comparisons crossed types.
#[derive(Debug)]
pub struct Results {
    query: Query,
    options: Options,
    walker: Walker,
    tally: Tally,
    yielded: usize,
}

impl Results {
    /// The column names, when the query fixes them. `select *` does not: its
    /// columns are the union over the rows, known only once they are all in.
    #[must_use]
    pub fn columns(&self) -> Option<Vec<String>> {
        match &self.query.select {
            Select::All => None,
            Select::Columns(projections) => {
                Some(projections.iter().map(Projection::column).collect())
            }
        }
    }

    /// What the scan has noticed so far. Complete once the iterator is done.
    #[must_use]
    pub fn tally(&self) -> &Tally {
        &self.tally
    }

    /// Take the tally, leaving an empty one.
    #[must_use]
    pub fn into_tally(self) -> Tally {
        self.tally
    }
}

impl Iterator for Results {
    type Item = Row;

    fn next(&mut self) -> Option<Row> {
        if self.query.limit.is_some_and(|limit| self.yielded >= limit) {
            return None;
        }
        loop {
            let candidate = self.walker.next(&mut self.tally)?;
            let flyleaf = match File::open(&candidate.absolute)
                .map_err(slpc::Error::from)
                .and_then(|file| slpc::flyleaf_of_with(file, self.options.limits))
            {
                Ok(doc) => Value::from_item(doc.as_item()).unwrap_or(Value::Table(Vec::new())),
                Err(e) => {
                    self.tally.skip(candidate.relative, e.to_string());
                    continue;
                }
            };
            let path = query_path(&candidate.relative);
            let verdict = eval::Verdict::of(&candidate.absolute, self.options.limits);
            let row = eval::Row {
                flyleaf: &flyleaf,
                path: &path,
                verdict: Some(&verdict),
            };
            if let Some(filter) = &self.query.filter {
                if eval::decide(filter, &row, &mut self.tally) != Truth::True {
                    continue;
                }
            }
            let cells = match &self.query.select {
                Select::All => flatten(&flyleaf, &path),
                Select::Columns(projections) => projections
                    .iter()
                    .map(|p| Cell {
                        column: p.column(),
                        value: row.lookup(&p.path).map(std::borrow::Cow::into_owned),
                    })
                    .collect(),
            };
            self.yielded += 1;
            return Some(Row { path, cells });
        }
    }
}

/// Every leaf of the flyleaf as a dotted column, after `@path`.
///
/// Arrays are leaves: an array of tables is one cell, rendered inline, since
/// unfolding it into rows is a different query shape.
fn flatten(flyleaf: &Value, path: &str) -> Vec<Cell> {
    let mut cells = vec![Cell {
        column: Path::ContainerPath.to_string(),
        value: Some(Value::String(path.to_owned())),
    }];
    let mut route = Vec::new();
    flatten_into(flyleaf, &mut route, &mut cells);
    cells
}

fn flatten_into(value: &Value, route: &mut Vec<Segment>, cells: &mut Vec<Cell>) {
    match value {
        Value::Table(entries) if !entries.is_empty() => {
            for (key, child) in entries {
                route.push(Segment::Key(key.clone()));
                flatten_into(child, route, cells);
                route.pop();
            }
        }
        _ if route.is_empty() => {}
        leaf => cells.push(Cell {
            column: Path::Keys(route.clone()).to_string(),
            value: Some(leaf.clone()),
        }),
    }
}

/// `@path` as a query sees it: the components joined by `/` on every platform,
/// and composed (NFC), so a query means the same thing everywhere and finds a
/// name whichever form the file system stored it in.
pub(crate) fn query_path(relative: &std::path::Path) -> String {
    use unicode_normalization::UnicodeNormalization;
    relative
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
        .nfc()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::query_path;
    use std::path::Path;

    #[test]
    fn a_query_path_joins_its_components_with_a_forward_slash() {
        let nested = Path::new("2026").join("q3").join("report.pdf.slpc");
        assert_eq!(query_path(&nested), "2026/q3/report.pdf.slpc");
        assert_eq!(query_path(Path::new("alone.slpc")), "alone.slpc");
    }

    #[test]
    fn a_query_path_is_composed_whichever_form_the_name_was_stored_in() {
        let composed = "Bericht-M\u{e4}rz.pdf.slpc";
        let decomposed = "Bericht-Ma\u{308}rz.pdf.slpc";
        assert_eq!(query_path(Path::new(decomposed)), composed);
        assert_eq!(query_path(Path::new(composed)), composed);
    }
}
