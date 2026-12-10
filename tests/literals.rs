//! A literal in a query means what the same spelling means in a flyleaf.
//!
//! Each case spells a literal, parses `v = <literal>` as a slipql condition and
//! as a TOML document, and requires the same value from both or a refusal from
//! both. The TOML side is `toml_edit`, the parser every flyleaf is read with.

// Author: David M. Anderson
// Built with AI assistance (Claude, Anthropic)

#![forbid(unsafe_code)]

use proptest::prelude::*;
use proptest::sample::select;
use slipql::ast::Predicate;
use slipql::slpc::toml_edit::DocumentMut;
use slipql::{parse_condition, Value};

fn slipql_reading(literal: &str) -> Option<Value> {
    match parse_condition(&format!("v = {literal}")).ok()? {
        Predicate::Compare { value, .. } => Some(value),
        other => panic!("`v = {literal}` parsed as {other:?}"),
    }
}

fn toml_reading(literal: &str) -> Option<Value> {
    let doc: DocumentMut = format!("v = {literal}\n").parse().ok()?;
    Value::from_item(doc.get("v")?)
}

/// Equal as values, with every NaN equal to every other.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Float(x), Value::Float(y)) => {
            x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan())
        }
        _ => a == b,
    }
}

fn agree(literal: &str) -> Result<(), TestCaseError> {
    let ours = slipql_reading(literal);
    let toml = toml_reading(literal);
    match (&ours, &toml) {
        (None, None) => Ok(()),
        (Some(a), Some(b)) if same(a, b) => Ok(()),
        _ => Err(TestCaseError::fail(format!(
            "`{literal}`: slipql {ours:?}, TOML {toml:?}"
        ))),
    }
}

fn spelled(alphabet: &'static str, max: usize) -> BoxedStrategy<String> {
    let chars: Vec<char> = alphabet.chars().collect();
    prop::collection::vec(select(chars), 1..=max)
        .prop_map(|v| v.into_iter().collect())
        .boxed()
}

fn one_of(choices: Vec<&'static str>) -> impl Strategy<Value = String> {
    select(choices).prop_map(str::to_owned)
}

fn number() -> impl Strategy<Value = String> {
    let sign = one_of(vec!["", "+", "-"]);
    let decimal = spelled("0123456789_", 22);
    let prefixed = (
        one_of(vec!["0x", "0o", "0b", "0X"]),
        spelled("0123456789abcdefABCDEF_", 18),
    )
        .prop_map(|(p, d)| format!("{p}{d}"));
    let fraction = prop::option::of(spelled("0123456789_", 6).prop_map(|d| format!(".{d}")));
    let exponent = prop::option::of(
        (
            one_of(vec!["e", "E"]),
            one_of(vec!["", "+", "-"]),
            spelled("0123456789_", 4),
        )
            .prop_map(|(e, s, d)| format!("{e}{s}{d}")),
    );
    let float = (decimal.clone(), fraction, exponent)
        .prop_map(|(i, f, e)| format!("{i}{}{}", f.unwrap_or_default(), e.unwrap_or_default()));
    let special = one_of(vec!["inf", "nan", "infinity", "NaN"]);
    (sign, prop_oneof![decimal, prefixed, float, special]).prop_map(|(s, b)| format!("{s}{b}"))
}

fn basic_string() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        one_of(vec![
            "a", "Z", " ", "é", "😀", "'", "\t", "\u{1}", "\u{7f}", "\r"
        ]),
        one_of(vec![
            r"\n",
            r"\t",
            r"\r",
            r"\b",
            r"\f",
            r#"\""#,
            r"\\",
            r"\e",
            r"\x41",
            r"\u00e9",
            r"\u00E9",
            r"\uD800",
            r"\uDFFF",
            r"\U0001F600",
            r"\U0010FFFF",
            r"\U00110000",
            r"\u12",
            r"\q",
            r"\ ",
        ]),
    ];
    prop::collection::vec(piece, 0..8).prop_map(|v| format!("\"{}\"", v.concat()))
}

fn literal_string() -> impl Strategy<Value = String> {
    prop::collection::vec(
        one_of(vec![
            "a", " ", "\\", "\"", "é", "%", "\t", "\u{1}", "\u{7f}",
        ]),
        0..8,
    )
    .prop_map(|v| format!("'{}'", v.concat()))
}

fn datetime() -> impl Strategy<Value = String> {
    let date = (
        one_of(vec!["2026", "1979", "2000", "1900", "0000", "2024"]),
        one_of(vec!["01", "02", "12", "13", "00"]),
        one_of(vec!["01", "28", "29", "30", "31", "32", "00"]),
    )
        .prop_map(|(y, m, d)| format!("{y}-{m}-{d}"))
        .boxed();
    let time = (
        one_of(vec!["00", "09", "23", "24"]),
        one_of(vec!["00", "59", "60"]),
        prop::option::of(one_of(vec![":00", ":59", ":60", ":61"])),
        prop::option::of(one_of(vec![".5", ".123456", ".1234567891", "."])),
    )
        .prop_map(|(h, m, s, f)| match s {
            Some(seconds) => format!("{h}:{m}{seconds}{}", f.unwrap_or_default()),
            None => format!("{h}:{m}"),
        })
        .boxed();
    let offset = prop::option::of(one_of(vec!["Z", "z", "+02:00", "-05:30", "+24:00", "+02"]));
    let joiner = one_of(vec!["T", "t", " "]);
    prop_oneof![
        date.clone(),
        time.clone(),
        (date, joiner, time, offset)
            .prop_map(|(d, j, t, o)| format!("{d}{j}{t}{}", o.unwrap_or_default())),
    ]
}

fn literal() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => number(),
        2 => basic_string(),
        1 => literal_string(),
        3 => datetime(),
        1 => one_of(vec!["true", "false", "True", "TRUE"]),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(20_000))]

    #[test]
    fn a_literal_reads_as_toml_reads_it(literal in literal()) {
        agree(&literal)?;
    }
}

#[test]
fn spellings_at_the_edges_read_as_toml_reads_them() {
    for literal in [
        "9223372036854775807",
        "-9223372036854775808",
        "9223372036854775808",
        "-9223372036854775809",
        "0x7fffffffffffffff",
        "0x8000000000000000",
        "1e308",
        "1e309",
        "-1e309",
        "4.9e-324",
        "1e-400",
        "-0.0",
        "+0.0",
        "-0",
        "+inf",
        "-nan",
        "1_000.000_1",
        "1e1_0",
        "\"\\u0000\"",
        "'C:\\Users\\'",
        "1979-05-27T07:32:00.999999999Z",
        "1979-05-27 07:32Z",
        "07:32",
        "00e0",
        "-04E-6",
        "804338_.91",
        "4_e-1",
        "1e_6",
        "+0x6f",
        "-0b1",
        "0_0",
        "\"\\x41\"",
        "\"\\xFF\"",
        "\"\\x4\"",
        "\"\\e\"",
        "\"a\u{1}\"",
        "\"a\u{7f}\"",
        "\"a\rb\"",
        "'a\u{1}'",
        "'a\tb'",
    ] {
        agree(literal).unwrap();
    }
}
