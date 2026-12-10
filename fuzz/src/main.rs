//! Throw malformed queries at the parser and the evaluator and watch what they do.
//!
//! slipcase-query hands whatever is typed into its query box to `slipql::parse`
//! and runs the result on a worker thread, so a panic or a runaway evaluation is
//! a broken window. This harness mutates valid queries at the token and the
//! character level, and evaluates every one that parses against flyleafs that
//! hold each TOML type, deep nesting, arrays of tables and long strings.
//!
//! It reports a panic, a case slower than `--slow-ms`, and an evaluation that
//! gives a different answer the second time. It cannot see a wrong answer:
//! `tests/literals.rs` and `tests/sqlite.rs` hold the semantics.
//!
//! Deterministic: the same `--seed` produces the same run. The input about to be
//! tried is written to `<out>/current.txt` before each case, so a run killed
//! for hanging leaves the query that hung it.
//!
//!     cargo run --release --manifest-path fuzz/Cargo.toml -- --cases 200000 --seed 7

// Author: David M. Anderson
// Built with AI assistance (Claude, Anthropic)

#![forbid(unsafe_code)]

use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::Parser;
use slipql::slpc::toml_edit::DocumentMut;
use slipql::{evaluate, parse, parse_condition, Truth};

#[derive(Parser)]
#[command(about = "Mutate slipql queries and run the results")]
struct Args {
    /// How many mutated queries to try.
    #[arg(long, default_value_t = 100_000)]
    cases: u64,
    /// The run is a function of this.
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Where to leave anything worth keeping.
    #[arg(long, default_value = "fuzz-findings")]
    out: PathBuf,
    /// A case taking longer than this is reported.
    #[arg(long, default_value_t = 1000)]
    slow_ms: u64,
}

/// xorshift64*, written out so a seed reproduces the same run on every version.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            usize::try_from(self.next() % n as u64).unwrap_or(0)
        }
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

const SEEDS: &[&str] = &[
    "title = 'Q3 report'",
    "priority >= 2 and priority < 5",
    "not (status in ('draft', 'void') or missing = 1)",
    "owner.name like 'K%' and owner.unit not ilike '%OPS%'",
    "tags contains 'finance' or tags[1] = 'draft'",
    "exists history[0].when and history[1].when > 2026-03-01",
    "created < 2026-03-01T09:00:00+01:00",
    "due = 2026-04-01 or at = 09:00:00 or local = 2026-01-01T08:00:00",
    "\"my key\".sub != 0x1f and score <= 2.5e0",
    "@path like '%.pdf.slpc' and deep.a.b.c.d.e.f = true",
    "long like '%a%a%a%a%a%a%b'",
    "n in (1, 2.0, -3, +inf, nan) and f != -0.0",
    "s like 'a\\%b\\_c\\\\' or s = \"\\u00e9\\U0001F600\\x41\\e\"",
];

const QUERIES: &[&str] = &[
    "select * from '.' where {c}",
    "select title, owner.name as \"who\", tags[0] from '.' recursive where {c} limit 3",
    "select @path from '.' where {c} limit 0",
];

const TOKENS: &[&str] = &[
    "select",
    "from",
    "where",
    "limit",
    "recursive",
    "as",
    "and",
    "or",
    "not",
    "exists",
    "in",
    "like",
    "ilike",
    "contains",
    "(",
    ")",
    ",",
    "=",
    "!=",
    "<",
    ">",
    "<=",
    ">=",
    "*",
    ".",
    "[",
    "]",
    "[0]",
    "[99999999999999999999]",
    "@path",
    "@size",
    "'x'",
    "\"x\"",
    "''",
    "\"\"",
    "'%'",
    "'\\'",
    "\"\\",
    "\"\\u",
    "\"\\uD800\"",
    "\"\\U00110000\"",
    "\"\\x\"",
    "3",
    "-3",
    "0x",
    "0x8000000000000000",
    "-9223372036854775808",
    "1e999",
    "1e-999",
    "inf",
    "-nan",
    "1_",
    "2026-02-30",
    "24:00:00",
    "2026-01-01T",
    "2026-01-01 09",
    "--",
    "#",
    "\n",
    "\t",
    "\u{0}",
    "é",
    "😀",
    "\u{7f}",
    "\u{feff}",
    "deep.a.b.c.d.e.f.g.h",
    "a.b.c.d.e.f.g.h.i.j",
];

const FLYLEAFS: &[&str] = &[
    r#"
slipcase_version = "1.1"
title = "Q3 report"
priority = 3
score = 2.5
status = "final"
"my key" = { sub = 31 }
created = 2026-03-01T09:00:00+01:00
due = 2026-04-01
at = 09:00:00
local = 2026-01-01T08:00:00
tags = ["draft", "finance", 3, 2.5, true, 2026-01-01, [1, [2, [3]]], { k = "v" }]
n = 2
f = -0.0
s = "a%b_c\\"
[content]
file = "report.pdf"
[owner]
name = "Kim"
unit = "ops"
[deep.a.b.c.d.e]
f = true
[[history]]
when = 2026-03-01
[[history]]
when = 2026-03-02
"#,
    "",
    "title = 3\ntags = \"not an array\"\nowner = [1, 2]\npriority = nan\nn = inf\n",
];

fn long_flyleaf() -> String {
    format!(
        "long = \"{}\"\ntitle = \"{}\"\n",
        "a".repeat(20_000),
        "é".repeat(5_000)
    )
}

fn deep_flyleaf() -> String {
    let mut doc = String::from("a = ");
    for _ in 0..60 {
        doc.push_str("{ b = ");
    }
    doc.push('1');
    for _ in 0..60 {
        doc.push_str(" }");
    }
    doc.push('\n');
    doc
}

const LITERALS: &[&str] = &[
    "0",
    "-1",
    "3",
    "2.5",
    "-0.0",
    "1e308",
    "inf",
    "-inf",
    "nan",
    "0x7fffffffffffffff",
    "-9223372036854775808",
    "true",
    "false",
    "'x'",
    "''",
    "'%'",
    "'K%'",
    "'%a%a%b'",
    "\"\\u00e9\"",
    "\"\\x41\"",
    "'Q3 report'",
    "'draft'",
    "2026-03-01",
    "2026-03-01T08:00:00Z",
    "2026-03-01T09:00:00+01:00",
    "2026-01-01T08:00:00",
    "09:00:00",
    "09:00:00.5",
];

const PATHS: &[&str] = &[
    "title",
    "priority",
    "score",
    "tags",
    "tags[0]",
    "tags[6][1][1][0]",
    "tags[7].k",
    "owner",
    "owner.name",
    "history[1].when",
    "deep.a.b.c.d.e.f",
    "\"my key\".sub",
    "@path",
    "long",
    "missing",
    "a.b.b.b.b.b.b.b.b.b.b",
    "created",
    "due",
    "at",
    "local",
    "n",
];

/// Whether a token stands where a literal does, so a literal can replace it.
fn is_literal(token: &str) -> bool {
    LITERALS.contains(&token)
        || token.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '\'' | '"' | '-' | '+'))
}

fn is_path(token: &str) -> bool {
    PATHS.contains(&token)
        || (token.starts_with(|c: char| c.is_ascii_alphabetic() || c == '@')
            && !TOKENS[..14].contains(&token))
}

fn tokens(text: &str) -> Vec<String> {
    text.split(' ').map(str::to_owned).collect()
}

fn mutate(seed: &str, rng: &mut Rng) -> String {
    let mut parts = tokens(seed);
    let rounds = if rng.below(2) == 0 {
        1
    } else {
        1 + rng.below(4)
    };
    for _ in 0..rounds {
        let at = rng.below(parts.len() + 1);
        match rng.below(12) {
            8..=10 if !parts.is_empty() => {
                let i = at.min(parts.len() - 1);
                if is_literal(&parts[i]) {
                    (*rng.pick(LITERALS)).clone_into(&mut parts[i]);
                } else if is_path(&parts[i]) {
                    (*rng.pick(PATHS)).clone_into(&mut parts[i]);
                }
            }
            0 | 1 => parts.insert(at.min(parts.len()), (*rng.pick(TOKENS)).to_owned()),
            2 if !parts.is_empty() => {
                parts.remove(at.min(parts.len() - 1));
            }
            3 if !parts.is_empty() => {
                let i = at.min(parts.len() - 1);
                (*rng.pick(TOKENS)).clone_into(&mut parts[i]);
            }
            4 if !parts.is_empty() => {
                let i = at.min(parts.len() - 1);
                let copy = parts[i].clone();
                parts.insert(i, copy);
            }
            5 => {
                let other = tokens(rng.pick(SEEDS));
                let from = rng.below(other.len());
                parts.splice(
                    at.min(parts.len())..at.min(parts.len()),
                    other[from..].iter().cloned(),
                );
            }
            6 if !parts.is_empty() => {
                let i = at.min(parts.len() - 1);
                let mut chars: Vec<char> = parts[i].chars().collect();
                if !chars.is_empty() {
                    let c = rng.below(chars.len());
                    let replacement = rng.pick(TOKENS).chars().next().unwrap_or('x');
                    chars[c] = replacement;
                }
                parts[i] = chars.into_iter().collect();
            }
            _ => {
                let joined = parts.join(" ");
                let mut chars: Vec<char> = joined.chars().collect();
                if !chars.is_empty() {
                    let cut = rng.below(chars.len());
                    chars.truncate(cut);
                }
                parts = tokens(&chars.into_iter().collect::<String>());
            }
        }
    }
    parts.join(" ")
}

#[derive(Default)]
struct Counts {
    parsed: u64,
    evaluated: u64,
    panics: u64,
    slow: u64,
    unsteady: u64,
}

fn run_case(input: &str, docs: &[DocumentMut], counts: &mut Counts) -> Result<(), String> {
    let as_query = parse(input).ok().and_then(|q| q.filter);
    let as_condition = parse_condition(input).ok();
    for predicate in as_query.iter().chain(as_condition.iter()) {
        counts.parsed += 1;
        for doc in docs {
            let first: Truth = evaluate(predicate, doc, "sub/report.pdf.slpc").0;
            let second = evaluate(predicate, doc, "sub/report.pdf.slpc").0;
            counts.evaluated += 1;
            if first != second {
                return Err(format!("{first:?} then {second:?}"));
            }
        }
    }
    Ok(())
}

fn keep(out: &std::path::Path, kind: &str, case: u64, input: &str) {
    let path = out.join(format!("{kind}-{case}.txt"));
    if let Err(e) = std::fs::write(&path, input) {
        eprintln!("could not write {}: {e}", path.display());
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    if let Err(e) = std::fs::create_dir_all(&args.out) {
        eprintln!("could not create {}: {e}", args.out.display());
        return ExitCode::from(2);
    }
    let mut sources: Vec<String> = FLYLEAFS.iter().map(|s| (*s).to_owned()).collect();
    sources.push(long_flyleaf());
    sources.push(deep_flyleaf());
    let docs: Vec<DocumentMut> = sources
        .iter()
        .map(|s| s.parse().expect("every fixed flyleaf is valid TOML"))
        .collect();
    let mut rng = Rng(args.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let slow = Duration::from_millis(args.slow_ms);
    let current = args.out.join("current.txt");
    let mut counts = Counts::default();
    panic::set_hook(Box::new(|_| {}));
    for case in 0..args.cases {
        let condition = mutate(rng.pick(SEEDS), &mut rng);
        let input = if rng.below(2) == 0 {
            condition
        } else {
            rng.pick(QUERIES).replace("{c}", &condition)
        };
        if let Err(e) = std::fs::write(&current, &input) {
            eprintln!("could not write {}: {e}", current.display());
            return ExitCode::from(2);
        }
        let started = Instant::now();
        let outcome =
            panic::catch_unwind(AssertUnwindSafe(|| run_case(&input, &docs, &mut counts)));
        let took = started.elapsed();
        match outcome {
            Err(_) => {
                counts.panics += 1;
                keep(&args.out, "panic", case, &input);
                println!("case {case}: panic on {input:?}");
            }
            Ok(Err(e)) => {
                counts.unsteady += 1;
                keep(&args.out, "unsteady", case, &input);
                println!("case {case}: {e} on {input:?}");
            }
            Ok(Ok(())) => {}
        }
        if took > slow {
            counts.slow += 1;
            keep(&args.out, "slow", case, &input);
            println!("case {case}: {} ms on {input:?}", took.as_millis());
        }
    }
    let _ = std::fs::remove_file(&current);
    println!(
        "{} cases, {} parsed, {} evaluations: {} panics, {} slow, {} unsteady",
        args.cases, counts.parsed, counts.evaluated, counts.panics, counts.slow, counts.unsteady
    );
    if counts.panics + counts.slow + counts.unsteady == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
