// Author: David M. Anderson
// Built with AI assistance (Claude, Anthropic)

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn pack(dir: &Path, content: &str, flyleaf: &str) {
    let doc = format!("slipcase_version = \"1.1\"\n{flyleaf}[content]\nfile = \"{content}\"\n");
    let doc: slpc::toml_edit::DocumentMut = doc.parse().unwrap();
    let out = fs::File::create(dir.join(format!("{content}.slpc"))).unwrap();
    slpc::pack_reader(content, &b"content bytes"[..], doc, out).unwrap();
}

fn tree() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    pack(dir.path(), "alpha.pdf", "title = \"Alpha\"\npriority = 1\n");
    pack(dir.path(), "beta.pdf", "title = \"Beta\"\npriority = 3\n");
    fs::create_dir(dir.path().join("sub")).unwrap();
    pack(
        &dir.path().join("sub"),
        "gamma.pdf",
        "title = \"Gamma\"\npriority = 2\n",
    );
    fs::write(dir.path().join("broken.slpc"), "not a zip").unwrap();
    dir
}

fn slipql(args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_slipql"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[test]
fn one_query_prints_tsv_in_a_pipe_and_its_notices_on_standard_error() {
    let dir = tree();
    let root = dir.path().to_str().unwrap();
    let out = slipql(
        &[root, "-e", "select title, priority where priority > 1"],
        "",
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "title\tpriority\nBeta\t3\n");
    assert!(
        text(&out.stderr).contains("note: skipped"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn a_skipped_file_is_named_as_at_path_names_it() {
    let dir = tree();
    fs::write(dir.path().join("sub").join("torn.slpc"), "not a zip").unwrap();
    let root = dir.path().to_str().unwrap();
    let out = slipql(&["-r", root, "-e", "select @path"], "");
    assert!(
        text(&out.stderr).contains("note: skipped sub/torn.slpc: "),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn a_container_deeper_than_the_old_windows_path_limit_is_read() {
    let dir = tree();
    let mut deep = dir.path().to_path_buf();
    for level in 0..12 {
        deep.push(format!("level-{level:02}-of-a-tree-deeper-than-max-path"));
    }
    fs::create_dir_all(&deep).unwrap();
    pack(&deep, "deep.pdf", "title = \"Deep\"\n");
    assert!(deep.join("deep.pdf.slpc").as_os_str().len() > 300);
    let root = dir.path().to_str().unwrap();
    let out = slipql(&["-r", root, "-e", "select title where title = 'Deep'"], "");
    assert_eq!(text(&out.stdout), "title\nDeep\n", "{}", text(&out.stderr));
}

#[test]
fn a_bound_directory_is_searched_below_with_recursive() {
    let dir = tree();
    let root = dir.path().to_str().unwrap();
    let out = slipql(
        &[
            root,
            "-r",
            "--no-header",
            "-e",
            "select title where priority = 2",
        ],
        "",
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "Gamma\n");
}

#[test]
fn json_is_chosen_by_either_flag() {
    let dir = tree();
    let root = dir.path().to_str().unwrap();
    for flag in [&["--json"][..], &["--mode", "json"][..]] {
        let mut args = vec![root, "-e", "select title where priority = 1"];
        args.extend_from_slice(flag);
        let out = slipql(&args, "");
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        let got = text(&out.stdout);
        assert!(
            got.contains("\"title\"") && got.contains("\"Alpha\""),
            "{got}"
        );
    }
}

#[test]
fn a_query_that_fails_exits_one() {
    let dir = tree();
    let root = dir.path().to_str().unwrap();
    let out = slipql(&[root, "-e", "select from where"], "");
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).starts_with("slipql: "),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn a_bad_command_line_exits_two() {
    let dir = tree();
    let root = dir.path().to_str().unwrap();
    let cases: [&[&str]; 4] = [
        &[root, "--json", "--mode", "csv", "-e", "select title"],
        &["-r", "-e", "select title"],
        &[root, "--mode", "xml", "-e", "select title"],
        &["--no-such-flag"],
    ];
    for args in cases {
        let out = slipql(args, "");
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?}: {}",
            text(&out.stderr)
        );
    }
}

#[test]
fn a_script_runs_every_line_and_exits_one_when_any_failed() {
    let dir = tree();
    let root = dir.path().to_str().unwrap();
    let script = "\
-- a comment
# another

select title where priority = 1
select from where
select title where priority = 3
";
    let out = slipql(&[root, "--no-header"], script);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(text(&out.stdout), "Alpha\nBeta\n");
    assert_eq!(
        text(&out.stderr).matches("slipql: ").count(),
        1,
        "{}",
        text(&out.stderr)
    );

    let clean = slipql(&[root, "--no-header"], "select title where priority = 1\n");
    assert_eq!(clean.status.code(), Some(0), "{}", text(&clean.stderr));
}

/// Run with standard output already closed, as `head` leaves it.
fn status_with_no_reader(args: &[&str], stdin: &str) -> Option<i32> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_slipql"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait().unwrap().code()
}

#[test]
fn a_reader_that_leaves_does_not_hide_an_earlier_failure() {
    let dir = tree();
    let root = dir.path().to_str().unwrap();
    assert_eq!(status_with_no_reader(&[root], "select title\n"), Some(0));
    assert_eq!(
        status_with_no_reader(&[root], "select from where\nselect title\n"),
        Some(1)
    );
}

#[test]
fn strict_exits_three_when_the_answer_may_be_incomplete() {
    let skipping = tree();
    let clean = tree();
    fs::remove_file(clean.path().join("broken.slpc")).unwrap();
    pack(clean.path(), "delta.pdf", "title = \"Delta\"\n");
    let skipping = skipping.path().to_str().unwrap();
    let clean = clean.path().to_str().unwrap();
    for (root, query, expected) in [
        (skipping, "select title", 3),
        (clean, "select title", 0),
        (clean, "select title where priority > 1", 0),
        (clean, "select title where title = 1", 3),
    ] {
        let plain = slipql(&[root, "-e", query], "");
        let strict = slipql(&[root, "--strict", "-e", query], "");
        assert_eq!(plain.status.code(), Some(0), "{query}");
        assert_eq!(strict.status.code(), Some(expected), "{query}");
        assert_eq!(plain.stdout, strict.stdout, "{query}");
        assert_eq!(plain.stderr, strict.stderr, "{query}");
    }
}

#[test]
fn a_strict_script_runs_every_line_and_a_failure_outranks_an_incomplete_answer() {
    let dir = tree();
    let root = dir.path().to_str().unwrap();
    for (script, expected) in [
        ("select title limit 0\nselect title\n", 3),
        ("select title\nselect title limit 0\n", 3),
        ("select title\nselect from where\n", 1),
        ("select from where\nselect title\n", 1),
        ("select title limit 0\n", 0),
    ] {
        let out = slipql(&[root, "--strict"], script);
        assert_eq!(out.status.code(), Some(expected), "{script}");
    }
    let out = slipql(
        &[root, "--strict", "--no-header"],
        "select title where priority = 1\nselect title where priority = 3\n",
    );
    assert_eq!(text(&out.stdout), "Alpha\nBeta\n");
}

#[test]
fn strict_does_not_vouch_for_output_nobody_read() {
    let dir = tree();
    let root = dir.path().to_str().unwrap();
    assert_eq!(
        status_with_no_reader(&[root, "--strict"], "select title\n"),
        Some(3)
    );
}
