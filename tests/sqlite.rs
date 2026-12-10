//! Where slipql's semantics are SQL's, slipql and SQLite decide alike.
//!
//! Each case builds a few rows and a predicate, evaluates the predicate per row
//! in slipql and in SQLite (an absent key as NULL), and requires the same truth
//! value, unknown included. Left out are the places GRAMMAR.md departs from SQL
//! on purpose: comparisons across type classes, `contains`, datetimes, `ilike`
//! and `exists`. Text holds only strings and number only numbers, so every
//! comparison stays within its class, and NaN is never generated because
//! SQLite stores it as NULL.

// Author: David M. Anderson
// Built with AI assistance (Claude, Anthropic)

#![forbid(unsafe_code)]

use proptest::prelude::*;
use proptest::sample::select;
use rusqlite::{params, Connection};
use slipql::slpc::toml_edit::{value, DocumentMut};
use slipql::{evaluate, parse_condition, Truth};

#[derive(Debug, Clone)]
enum Number {
    Integer(i64),
    Float(f64),
}

#[derive(Debug, Clone)]
struct Row {
    text: Option<String>,
    number: Option<Number>,
}

#[derive(Debug, Clone)]
enum Pred {
    Text(&'static str, String),
    Number(&'static str, Number),
    TextIn(Vec<String>),
    NumberIn(Vec<Number>),
    Like(String),
    Not(Box<Pred>),
    And(Box<Pred>, Box<Pred>),
    Or(Box<Pred>, Box<Pred>),
}

const OPS: [&str; 6] = ["=", "!=", "<", ">", "<=", ">="];

fn number_spelling(n: &Number) -> String {
    match n {
        Number::Integer(i) => i.to_string(),
        Number::Float(f) if f.is_infinite() => if *f > 0.0 { "inf" } else { "-inf" }.to_owned(),
        Number::Float(f) => format!("{f:?}"),
    }
}

fn sql_number(n: &Number) -> String {
    match n {
        Number::Float(f) if f.is_infinite() => if *f > 0.0 { "9e999" } else { "-9e999" }.to_owned(),
        other => number_spelling(other),
    }
}

fn list(items: impl Iterator<Item = String>) -> String {
    items.collect::<Vec<_>>().join(", ")
}

impl Pred {
    fn slipql(&self) -> String {
        match self {
            Pred::Text(op, s) => format!("text {op} '{s}'"),
            Pred::Number(op, n) => format!("number {op} {}", number_spelling(n)),
            Pred::TextIn(v) => format!("text in ({})", list(v.iter().map(|s| format!("'{s}'")))),
            Pred::NumberIn(v) => format!("number in ({})", list(v.iter().map(number_spelling))),
            Pred::Like(p) => format!("text like '{p}'"),
            Pred::Not(p) => format!("not ({})", p.slipql()),
            Pred::And(a, b) => format!("({}) and ({})", a.slipql(), b.slipql()),
            Pred::Or(a, b) => format!("({}) or ({})", a.slipql(), b.slipql()),
        }
    }

    fn sql(&self) -> String {
        match self {
            Pred::Text(op, s) => format!("text {op} '{s}'"),
            Pred::Number(op, n) => format!("number {op} {}", sql_number(n)),
            Pred::TextIn(v) => format!("text IN ({})", list(v.iter().map(|s| format!("'{s}'")))),
            Pred::NumberIn(v) => format!("number IN ({})", list(v.iter().map(sql_number))),
            Pred::Like(p) => format!("text LIKE '{p}' ESCAPE '\\'"),
            Pred::Not(p) => format!("NOT ({})", p.sql()),
            Pred::And(a, b) => format!("({}) AND ({})", a.sql(), b.sql()),
            Pred::Or(a, b) => format!("({}) OR ({})", a.sql(), b.sql()),
        }
    }
}

fn text() -> impl Strategy<Value = String> {
    prop::collection::vec(select(vec!["a", "b", "B", "é", "%", "_", " "]), 0..4)
        .prop_map(|v| v.concat())
}

fn pattern() -> impl Strategy<Value = String> {
    prop::collection::vec(
        select(vec![
            "a", "b", "B", "é", "%", "_", "\\%", "\\_", "\\a", "\\\\",
        ]),
        0..5,
    )
    .prop_map(|v| v.concat())
}

fn number() -> impl Strategy<Value = Number> {
    prop_oneof![
        (-3i64..=3).prop_map(Number::Integer),
        select(vec![
            -1.5,
            -0.0,
            0.0,
            0.5,
            1.0,
            2.0,
            2.5,
            f64::INFINITY,
            f64::NEG_INFINITY
        ])
        .prop_map(Number::Float),
    ]
}

fn row() -> impl Strategy<Value = Row> {
    (prop::option::of(text()), prop::option::of(number()))
        .prop_map(|(text, number)| Row { text, number })
}

fn predicate() -> impl Strategy<Value = Pred> {
    let leaf = prop_oneof![
        (select(OPS.to_vec()), text()).prop_map(|(op, s)| Pred::Text(op, s)),
        (select(OPS.to_vec()), number()).prop_map(|(op, n)| Pred::Number(op, n)),
        prop::collection::vec(text(), 1..4).prop_map(Pred::TextIn),
        prop::collection::vec(number(), 1..4).prop_map(Pred::NumberIn),
        pattern().prop_map(Pred::Like),
    ];
    leaf.prop_recursive(3, 12, 2, |inner| {
        prop_oneof![
            inner.clone().prop_map(|p| Pred::Not(Box::new(p))),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| Pred::And(Box::new(a), Box::new(b))),
            (inner.clone(), inner).prop_map(|(a, b)| Pred::Or(Box::new(a), Box::new(b))),
        ]
    })
}

fn flyleaf(row: &Row) -> DocumentMut {
    let mut doc = DocumentMut::new();
    if let Some(t) = &row.text {
        doc["text"] = value(t.as_str());
    }
    match row.number {
        Some(Number::Integer(i)) => doc["number"] = value(i),
        Some(Number::Float(f)) => doc["number"] = value(f),
        None => {}
    }
    doc
}

fn sqlite_truths(rows: &[Row], pred: &Pred) -> Vec<Truth> {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA case_sensitive_like = ON; CREATE TABLE t (id INTEGER, text TEXT, number);",
    )
    .unwrap();
    for (id, row) in rows.iter().enumerate() {
        let number: Option<rusqlite::types::Value> = row.number.as_ref().map(|n| match n {
            Number::Integer(i) => (*i).into(),
            Number::Float(f) => (*f).into(),
        });
        db.execute(
            "INSERT INTO t VALUES (?1, ?2, ?3)",
            params![i64::try_from(id).unwrap(), row.text, number],
        )
        .unwrap();
    }
    let sql = format!(
        "SELECT CASE WHEN {p} THEN 2 WHEN NOT ({p}) THEN 0 ELSE 1 END FROM t ORDER BY id",
        p = pred.sql()
    );
    let mut statement = db.prepare(&sql).unwrap();
    statement
        .query_map([], |r| r.get::<_, i64>(0))
        .unwrap()
        .map(|t| match t.unwrap() {
            2 => Truth::True,
            0 => Truth::False,
            _ => Truth::Unknown,
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(5_000))]

    #[test]
    fn slipql_and_sqlite_decide_each_row_alike(
        rows in prop::collection::vec(row(), 1..6),
        pred in predicate(),
    ) {
        let condition = pred.slipql();
        let parsed = parse_condition(&condition).unwrap();
        let ours: Vec<Truth> = rows.iter().map(|r| evaluate(&parsed, &flyleaf(r), "x").0).collect();
        let theirs = sqlite_truths(&rows, &pred);
        prop_assert_eq!(ours, theirs, "{} over {:?}", condition, rows);
    }
}
