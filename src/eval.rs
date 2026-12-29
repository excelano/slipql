//! Deciding a `where` clause for one row.
//!
//! Three-valued: a comparison against an absent key, or across type classes,
//! is unknown rather than false, and a row is kept only when the whole clause
//! is true. `exists` is the one test that is never unknown.
//
// Author: David M. Anderson
// Built with AI assistance (Claude, Anthropic)

use std::borrow::Cow;
use std::cell::OnceCell;
use std::cmp::Ordering;
use std::fs::File;

use crate::ast::{Op, Path, Predicate, Segment};
use crate::notice::Tally;
use crate::value::{Kind, Value};

/// The result of a predicate under three-valued logic.
/// What a condition says of one row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Truth {
    /// The condition holds.
    True,
    /// The condition does not hold.
    False,
    /// The condition cannot be decided: a key is absent, or a comparison
    /// crossed types.
    Unknown,
}

impl Truth {
    fn from_bool(b: bool) -> Self {
        if b {
            Self::True
        } else {
            Self::False
        }
    }

    fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }

    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            _ => Self::Unknown,
        }
    }

    fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::True, _) | (_, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            _ => Self::Unknown,
        }
    }
}

/// One row as the evaluator sees it: the flyleaf, the container's path, and
/// the file to validate should the query ask for `@verdict`.
pub(crate) struct Row<'a> {
    pub flyleaf: &'a Value,
    pub path: &'a str,
    pub verdict: Option<&'a Verdict<'a>>,
}

/// A container's verdict, found the first time a query asks for it, so a query
/// that never mentions `@verdict` never pays for validation.
pub(crate) struct Verdict<'a> {
    file: &'a std::path::Path,
    limits: slpc::Limits,
    known: OnceCell<Option<&'static str>>,
}

impl<'a> Verdict<'a> {
    pub(crate) fn of(file: &'a std::path::Path, limits: slpc::Limits) -> Self {
        Self {
            file,
            limits,
            known: OnceCell::new(),
        }
    }

    fn get(&self) -> Option<&'static str> {
        *self.known.get_or_init(|| {
            let file = File::open(self.file).ok()?;
            match slpc::validate_with(file, self.limits).ok()? {
                slpc::Verdict::Conformant => Some("conformant"),
                slpc::Verdict::NonConformant(_) => Some("non-conformant"),
                slpc::Verdict::OutOfScope(_) => Some("out-of-scope"),
                slpc::Verdict::Undetermined(_) => Some("undetermined"),
                _ => None,
            }
        })
    }
}

impl Row<'_> {
    /// The value at a path, or `None` when any step of it is absent.
    pub(crate) fn lookup(&self, path: &Path) -> Option<Cow<'_, Value>> {
        match path {
            Path::ContainerPath => Some(Cow::Owned(Value::String(self.path.to_owned()))),
            Path::Verdict => self
                .verdict?
                .get()
                .map(|v| Cow::Owned(Value::String(v.to_owned()))),
            Path::Keys(segments) => resolve(self.flyleaf, segments).map(Cow::Borrowed),
        }
    }
}

/// Walk a route of keys and indexes through a value.
pub(crate) fn resolve<'a>(root: &'a Value, segments: &[Segment]) -> Option<&'a Value> {
    let mut current = root;
    for segment in segments {
        current = match (segment, current) {
            (Segment::Key(key), Value::Table(entries)) => {
                &entries.iter().find(|(k, _)| k == key)?.1
            }
            (Segment::Index(i), Value::Array(items)) => items.get(*i)?,
            _ => return None,
        };
    }
    Some(current)
}

/// Decide a predicate for a row, adding the type mismatches it met to `tally`.
pub(crate) fn decide(predicate: &Predicate, row: &Row<'_>, tally: &mut Tally) -> Truth {
    let mut crossed = Tally::default();
    let truth = eval(predicate, row, &mut crossed);
    tally.add_row(crossed);
    truth
}

fn eval(predicate: &Predicate, row: &Row<'_>, tally: &mut Tally) -> Truth {
    match predicate {
        Predicate::Or(a, b) => eval(a, row, tally).or(eval(b, row, tally)),
        Predicate::And(a, b) => eval(a, row, tally).and(eval(b, row, tally)),
        Predicate::Not(inner) => eval(inner, row, tally).not(),
        Predicate::Exists(path) => Truth::from_bool(row.lookup(path).is_some()),
        Predicate::Compare { path, op, value } => {
            let Some(actual) = row.lookup(path) else {
                return Truth::Unknown;
            };
            match compare(&actual, value, path, tally) {
                Some(ordering) => Truth::from_bool(match op {
                    Op::Eq => ordering == Ordering::Equal,
                    Op::Ne => ordering != Ordering::Equal,
                    Op::Lt => ordering == Ordering::Less,
                    Op::Gt => ordering == Ordering::Greater,
                    Op::Le => ordering != Ordering::Greater,
                    Op::Ge => ordering != Ordering::Less,
                }),
                None => Truth::Unknown,
            }
        }
        Predicate::In { path, values } => {
            let Some(actual) = row.lookup(path) else {
                return Truth::Unknown;
            };
            let mut crossed = Tally::default();
            let mut result = Truth::False;
            for candidate in values {
                match compare(&actual, candidate, path, &mut crossed) {
                    Some(Ordering::Equal) => return Truth::True,
                    Some(_) => {}
                    None => result = Truth::Unknown,
                }
            }
            tally.add_row(crossed);
            result
        }
        Predicate::Contains { path, value } => {
            let Some(actual) = row.lookup(path) else {
                return Truth::Unknown;
            };
            let Value::Array(items) = actual.as_ref() else {
                tally.mismatch(path, actual.kind(), Kind::Array);
                return Truth::Unknown;
            };
            Truth::from_bool(
                items
                    .iter()
                    .any(|item| item.compare(value) == Some(Ordering::Equal)),
            )
        }
        Predicate::Like {
            path,
            pattern,
            case_insensitive,
        } => {
            let Some(actual) = row.lookup(path) else {
                return Truth::Unknown;
            };
            let Value::String(text) = actual.as_ref() else {
                tally.mismatch(path, actual.kind(), Kind::String);
                return Truth::Unknown;
            };
            Truth::from_bool(if *case_insensitive {
                like(&text.to_lowercase(), &pattern.to_lowercase())
            } else {
                like(text, pattern)
            })
        }
    }
}

/// Compare a row's value with a literal, tallying a class mismatch.
fn compare(actual: &Value, literal: &Value, path: &Path, tally: &mut Tally) -> Option<Ordering> {
    let ordering = actual.compare(literal);
    if ordering.is_none() && !same_class(actual.kind(), literal.kind()) {
        tally.mismatch(path, actual.kind(), literal.kind());
    }
    ordering
}

fn same_class(a: Kind, b: Kind) -> bool {
    matches!(
        (a, b),
        (Kind::Integer | Kind::Float, Kind::Integer | Kind::Float)
    ) || a == b
}

/// SQL `like`: `%` matches any run, `_` one character, and a backslash
/// takes the next pattern character literally.
///
/// Only the most recent `%` is ever revisited, so the match runs in time
/// proportional to the text's length times the pattern's.
pub(crate) fn like(text: &str, pattern: &str) -> bool {
    let text: Vec<char> = text.chars().collect();
    let Some(pattern) = like_steps(pattern) else {
        return false;
    };
    let (mut t, mut p) = (0, 0);
    let mut resume: Option<(usize, usize)> = None;
    while t < text.len() {
        match pattern.get(p) {
            Some(Step::Any) => {
                resume = Some((p + 1, t));
                p += 1;
                continue;
            }
            Some(Step::One) => {
                t += 1;
                p += 1;
                continue;
            }
            Some(Step::Char(c)) if *c == text[t] => {
                t += 1;
                p += 1;
                continue;
            }
            _ => {}
        }
        let Some((after_any, from)) = resume else {
            return false;
        };
        p = after_any;
        t = from + 1;
        resume = Some((after_any, t));
    }
    pattern[p..].iter().all(|step| matches!(step, Step::Any))
}

enum Step {
    Any,
    One,
    Char(char),
}

/// The pattern as steps, or `None` when it ends in a backslash with nothing to escape.
fn like_steps(pattern: &str) -> Option<Vec<Step>> {
    let mut steps = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        steps.push(match c {
            '%' => Step::Any,
            '_' => Step::One,
            '\\' => Step::Char(chars.next()?),
            literal => Step::Char(literal),
        });
    }
    Some(steps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse;

    const DOC: &str = r#"
slipcase_version = "1.1"
title = "Q3 report"
priority = 3
score = 2.5
final = true
created = 2026-03-01T09:00:00+01:00
due = 2026-04-01
tags = ["draft", "finance"]
[content]
file = "report.pdf"
[owner]
name = "Kim"
"#;

    fn doc() -> Value {
        let parsed: slpc::toml_edit::DocumentMut = DOC.parse().unwrap();
        Value::from_item(parsed.as_item()).unwrap()
    }

    fn run(clause: &str) -> (Truth, Tally) {
        let q = parse(&format!("select * from '.' where {clause}")).unwrap();
        let flyleaf = doc();
        let row = Row {
            flyleaf: &flyleaf,
            path: "a/report.pdf.slpc",
            verdict: None,
        };
        let mut tally = Tally::default();
        let truth = decide(q.filter.as_ref().unwrap(), &row, &mut tally);
        (truth, tally)
    }

    fn truth(clause: &str) -> Truth {
        run(clause).0
    }

    #[test]
    fn comparisons() {
        assert_eq!(truth("priority = 3"), Truth::True);
        assert_eq!(truth("priority != 3"), Truth::False);
        assert_eq!(truth("priority > 2.5"), Truth::True);
        assert_eq!(truth("score <= 2.5"), Truth::True);
        assert_eq!(truth("title = \"Q3 report\""), Truth::True);
        assert_eq!(truth("title < \"R\""), Truth::True);
        assert_eq!(truth("final = true"), Truth::True);
        assert_eq!(truth("owner.name = 'Kim'"), Truth::True);
        assert_eq!(truth("content.file like '%.pdf'"), Truth::True);
        assert_eq!(truth("@path like 'a/%'"), Truth::True);
    }

    #[test]
    fn datetimes() {
        assert_eq!(truth("created = 2026-03-01T08:00:00Z"), Truth::True);
        assert_eq!(truth("created < 2026-03-01T08:00:01Z"), Truth::True);
        assert_eq!(truth("due >= 2026-04-01"), Truth::True);
        assert_eq!(truth("due = 2026-04-01T00:00:00"), Truth::Unknown);
    }

    #[test]
    fn absent_is_unknown_and_exists_is_not() {
        assert_eq!(truth("missing = 1"), Truth::Unknown);
        assert_eq!(truth("missing != 1"), Truth::Unknown);
        assert_eq!(truth("not missing = 1"), Truth::Unknown);
        assert_eq!(truth("exists missing"), Truth::False);
        assert_eq!(truth("not exists missing"), Truth::True);
        assert_eq!(truth("exists owner.name"), Truth::True);
        assert_eq!(truth("exists owner.name.deeper"), Truth::False);
        assert_eq!(truth("exists tags[1]"), Truth::True);
        assert_eq!(truth("exists tags[2]"), Truth::False);
        assert_eq!(truth("missing = 1 or priority = 3"), Truth::True);
        assert_eq!(truth("missing = 1 and priority = 3"), Truth::Unknown);
        assert_eq!(truth("missing = 1 and priority = 4"), Truth::False);
    }

    /// SQL's three-valued logic computed independently of `Truth`: false,
    /// unknown and true ranked 0, 1, 2, with `and` the minimum, `or` the
    /// maximum and `not` the reflection.
    #[derive(Clone)]
    struct Expr {
        clause: String,
        rank: u8,
    }

    fn rank(t: Truth) -> u8 {
        match t {
            Truth::False => 0,
            Truth::Unknown => 1,
            Truth::True => 2,
        }
    }

    fn combine(exprs: &[Expr]) -> Vec<Expr> {
        let mut out = Vec::new();
        for a in exprs {
            out.push(Expr {
                clause: format!("not ({})", a.clause),
                rank: 2 - a.rank,
            });
            for b in exprs {
                out.push(Expr {
                    clause: format!("({}) and ({})", a.clause, b.clause),
                    rank: a.rank.min(b.rank),
                });
                out.push(Expr {
                    clause: format!("({}) or ({})", a.clause, b.clause),
                    rank: a.rank.max(b.rank),
                });
            }
        }
        out
    }

    #[test]
    fn and_or_not_follow_the_three_valued_truth_table_to_depth_two() {
        let leaves = vec![
            Expr {
                clause: "priority = 3".into(),
                rank: 2,
            },
            Expr {
                clause: "priority = 4".into(),
                rank: 0,
            },
            Expr {
                clause: "missing = 1".into(),
                rank: 1,
            },
            Expr {
                clause: "priority = 'three'".into(),
                rank: 1,
            },
            Expr {
                clause: "exists owner.name".into(),
                rank: 2,
            },
            Expr {
                clause: "exists missing".into(),
                rank: 0,
            },
        ];
        let mut depth_one = leaves.clone();
        depth_one.extend(combine(&leaves));
        let depth_two = combine(&depth_one);
        for e in depth_one.iter().chain(&depth_two) {
            assert_eq!(rank(truth(&e.clause)), e.rank, "{}", e.clause);
        }
        let unbracketed = [
            ("not priority = 4 and missing = 1", 1),
            ("not missing = 1 or priority = 3", 2),
            ("priority = 4 or missing = 1 and priority = 3", 1),
            ("priority = 3 or missing = 1 and priority = 4", 2),
            ("not not missing = 1", 1),
        ];
        for (clause, expected) in unbracketed {
            assert_eq!(rank(truth(clause)), expected, "{clause}");
        }
    }

    #[test]
    fn not_before_a_test_means_not_before_the_comparison() {
        for path in ["priority", "missing", "title"] {
            for (infix, prefix) in [
                (
                    format!("{path} not in (3, 4)"),
                    format!("not {path} in (3, 4)"),
                ),
                (
                    format!("{path} not like 'Q%'"),
                    format!("not {path} like 'Q%'"),
                ),
                (
                    format!("{path} not ilike 'q%'"),
                    format!("not {path} ilike 'q%'"),
                ),
                (
                    format!("{path} not contains 'draft'"),
                    format!("not {path} contains 'draft'"),
                ),
            ] {
                assert_eq!(truth(&infix), truth(&prefix), "{infix}");
            }
        }
        assert_eq!(truth("missing not in (1)"), Truth::Unknown);
        assert_eq!(truth("tags not contains 'draft'"), Truth::False);
    }

    #[test]
    fn mismatches_are_unknown_and_counted() {
        let (t, tally) = run("priority = \"3\"");
        assert_eq!(t, Truth::Unknown);
        let counts = tally.mismatches();
        assert_eq!(counts.len(), 1);
        assert_eq!(counts[0].0.to_string(), "priority");
        assert_eq!(
            (counts[0].1, counts[0].2, counts[0].3),
            (Kind::Integer, Kind::String, 1)
        );
        let (t, tally) = run("tags = \"draft\"");
        assert_eq!(t, Truth::Unknown);
        assert_eq!(tally.mismatches()[0].1, Kind::Array);
        let (t, tally) = run("priority like '3'");
        assert_eq!(t, Truth::Unknown);
        assert_eq!(tally.mismatches()[0].2, Kind::String);
        let (t, tally) = run("title contains 'Q'");
        assert_eq!(t, Truth::Unknown);
        assert_eq!(tally.mismatches()[0].2, Kind::Array);
        let (t, tally) = run("score = nan");
        assert_eq!(t, Truth::Unknown);
        assert_eq!(tally.mismatches(), []);
    }

    #[test]
    fn in_reports_a_crossing_only_when_nothing_in_the_list_matched() {
        let (t, tally) = run("priority in (\"3\", 3)");
        assert_eq!(t, Truth::True);
        assert!(tally.is_empty(), "{tally:?}");
        let (t, tally) = run("priority in (\"3\", 4)");
        assert_eq!(t, Truth::Unknown);
        assert_eq!(tally.mismatches().len(), 1);
    }

    #[test]
    fn a_row_counts_once_however_many_literals_it_crosses() {
        for clause in [
            "priority in ('7', '8', '9')",
            "priority = '7' or priority = '8'",
        ] {
            let (_, tally) = run(clause);
            let counts = tally.mismatches();
            assert_eq!(counts.len(), 1, "{clause}");
            assert_eq!(counts[0].3, 1, "{clause}");
        }
    }

    #[test]
    fn membership() {
        assert_eq!(truth("tags contains 'draft'"), Truth::True);
        assert_eq!(truth("tags contains 'x'"), Truth::False);
        assert_eq!(truth("tags contains 1"), Truth::False);
        assert_eq!(truth("tags[0] = 'draft'"), Truth::True);
        assert_eq!(truth("priority in (1, 2, 3)"), Truth::True);
        assert_eq!(truth("priority in (1, 2)"), Truth::False);
        assert_eq!(truth("priority not in (1, 2)"), Truth::True);
        assert_eq!(truth("priority in (1, '3')"), Truth::Unknown);
        assert_eq!(truth("priority in ('3', 3)"), Truth::True);
    }

    #[test]
    fn like_runs_in_time_proportional_to_text_and_pattern() {
        let text = "a".repeat(20_000);
        let groups = "%a".repeat(8);
        let started = std::time::Instant::now();
        assert!(!like(&text, &format!("{groups}%b")));
        assert!(like(&text, &format!("{groups}%")));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    /// The definition `like` must agree with: try every split at each `%`.
    fn like_by_definition(text: &[char], pattern: &[char]) -> bool {
        match pattern.first() {
            None => text.is_empty(),
            Some('%') => (0..=text.len()).any(|i| like_by_definition(&text[i..], &pattern[1..])),
            Some('_') => !text.is_empty() && like_by_definition(&text[1..], &pattern[1..]),
            Some('\\') => pattern.get(1).is_some_and(|&escaped| {
                text.first() == Some(&escaped) && like_by_definition(&text[1..], &pattern[2..])
            }),
            Some(&literal) => {
                text.first() == Some(&literal) && like_by_definition(&text[1..], &pattern[1..])
            }
        }
    }

    /// Every string up to `len` characters over `alphabet`.
    fn strings(alphabet: &[char], len: usize) -> Vec<String> {
        let mut all = vec![String::new()];
        let mut last = vec![String::new()];
        for _ in 0..len {
            last = last
                .iter()
                .flat_map(|s| alphabet.iter().map(move |&c| format!("{s}{c}")))
                .collect();
            all.extend(last.iter().cloned());
        }
        all
    }

    #[test]
    fn like_agrees_with_its_definition_on_every_small_case() {
        let texts = strings(&['a', 'b', '%', '\\'], 5);
        let patterns = strings(&['a', 'b', '%', '_', '\\'], 4);
        for pattern in &patterns {
            let p: Vec<char> = pattern.chars().collect();
            for text in &texts {
                let t: Vec<char> = text.chars().collect();
                assert_eq!(
                    like(text, pattern),
                    like_by_definition(&t, &p),
                    "{text:?} like {pattern:?}"
                );
            }
        }
    }

    #[test]
    fn like_patterns() {
        assert!(like("report.pdf", "%.pdf"));
        assert!(like("report.pdf", "report%"));
        assert!(like("report.pdf", "r_port.pdf"));
        assert!(!like("report.pdf", "r_ort.pdf"));
        assert!(like("100%", "100\\%"));
        assert!(!like("1000", "100\\%"));
        assert!(like("a_b", "a\\_b"));
        assert!(like("", "%"));
        assert!(!like("", "_"));
        assert!(like("abc", "%%c"));
        assert!(like("ünïcode", "_n_code"));
        assert_eq!(truth("title ilike 'q3%'"), Truth::True);
        assert_eq!(truth("title like 'q3%'"), Truth::False);
        assert_eq!(truth("title not like 'q3%'"), Truth::True);
        assert!(like(&"STRAßE".to_lowercase(), "straße"));
        assert!(!like(&"straße".to_lowercase(), &"STRASSE".to_lowercase()));
        assert!(!like("a", "a\\"));
    }
}
