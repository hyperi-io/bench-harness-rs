// Project:   bench-harness
// File:      crates/bench-harness/src/bin/bench-report.rs
// Purpose:   Print a markdown or HTML report table from BENCH_ROW result lines
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Prints a markdown or HTML table from the `BENCH_ROW` result lines in a file, or stdin for `-`.
//! The `report` module docs list the tables and the fields each reads.
//!
//! ```text
//! bench-report [--table values|ab|versus] [--format md|html] [--page] [--metric NAME]
//!              [--subject NAME] [--title TEXT] <rows.jsonl|->
//! ```

use std::io::{Read, Write};
use std::process::ExitCode;

use bench_harness::report::{Format, Options, Table, render};

const USAGE: &str = "usage: bench-report [--table values|ab|versus] [--format md|html] [--page] \
                     [--metric NAME] [--subject NAME] [--title TEXT] <rows.jsonl|->";

fn main() -> ExitCode {
    match run(std::env::args().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("bench-report: {problem}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: impl Iterator<Item = String>) -> Result<(), String> {
    let text = match arguments(args)? {
        Some((options, path)) => render(&read(&path)?, &options).map_err(|err| err.to_string())?,
        None => format!("{USAGE}\n"),
    };
    std::io::stdout()
        .lock()
        .write_all(text.as_bytes())
        .map_err(|err| format!("stdout: {err}"))
}

/// The options and the rows path, `None` for `--help`.
fn arguments(mut args: impl Iterator<Item = String>) -> Result<Option<(Options, String)>, String> {
    let mut options = Options::default();
    let (mut html, mut page, mut path) = (false, false, None);
    // Hand-parsed: seven flags don't justify a parser dependency.
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| format!("{arg} needs a value\n{USAGE}"))
        };
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--table" => {
                options.table = match value()?.as_str() {
                    "values" => Table::Values,
                    "ab" => Table::Ab,
                    "versus" => Table::Versus,
                    _ => return Err(format!("--table takes values, ab or versus\n{USAGE}")),
                }
            }
            "--format" => {
                html = match value()?.as_str() {
                    "md" => false,
                    "html" => true,
                    _ => return Err(format!("--format takes md or html\n{USAGE}")),
                }
            }
            "--page" => page = true,
            "--metric" => options.metric = Some(value()?),
            "--subject" => options.subject = Some(value()?),
            "--title" => options.title = Some(value()?),
            _ if path.is_none() && (arg == "-" || !arg.starts_with('-')) => path = Some(arg),
            _ => return Err(format!("unexpected {arg}\n{USAGE}")),
        }
    }
    options.format = match (html, page) {
        (false, false) => Format::Markdown,
        (false, true) => return Err(format!("--page needs --format html\n{USAGE}")),
        (true, false) => Format::HtmlFragment,
        (true, true) => Format::HtmlPage,
    };
    let path = path.ok_or_else(|| format!("no rows file\n{USAGE}"))?;
    Ok(Some((options, path)))
}

/// The rows file, or stdin for `-`.
fn read(path: &str) -> Result<String, String> {
    let text = if path == "-" {
        let mut text = String::new();
        std::io::stdin()
            .lock()
            .read_to_string(&mut text)
            .map(|_| text)
    } else {
        std::fs::read_to_string(path)
    };
    text.map_err(|err| format!("{path}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The options and path, `None` for help, or the start of the error.
    type Want<'a> = Result<Option<(Options, &'a str)>, &'a str>;

    #[test]
    fn arguments_set_the_options_or_say_what_is_wrong() {
        let set =
            |table, format, metric: Option<&str>, subject: Option<&str>, title: Option<&str>| {
                let mut options = Options::default();
                options.table = table;
                options.format = format;
                options.metric = metric.map(str::to_owned);
                options.subject = subject.map(str::to_owned);
                options.title = title.map(str::to_owned);
                options
            };
        let plain = set(Table::Values, Format::Markdown, None, None, None);
        let cases: [(&[&str], Want<'_>); 14] = [
            (&["rows.jsonl"], Ok(Some((plain.clone(), "rows.jsonl")))),
            (&["-"], Ok(Some((plain, "-")))),
            (
                &[
                    "--table", "ab", "--format", "html", "--page", "--metric", "m", "--title",
                    "A & B", "-",
                ],
                Ok(Some((
                    set(Table::Ab, Format::HtmlPage, Some("m"), None, Some("A & B")),
                    "-",
                ))),
            ),
            (
                &[
                    "--format",
                    "html",
                    "--table",
                    "versus",
                    "--subject",
                    "the parser",
                    "x",
                ],
                Ok(Some((
                    set(
                        Table::Versus,
                        Format::HtmlFragment,
                        None,
                        Some("the parser"),
                        None,
                    ),
                    "x",
                ))),
            ),
            (
                &["--format", "md", "x"],
                Ok(Some((
                    set(Table::Values, Format::Markdown, None, None, None),
                    "x",
                ))),
            ),
            (&["x", "--help"], Ok(None)),
            (&[], Err("no rows file")),
            (&["--page", "x"], Err("--page needs --format html")),
            (
                &["--table", "pie", "x"],
                Err("--table takes values, ab or versus"),
            ),
            (&["--format", "pdf", "x"], Err("--format takes md or html")),
            (&["x", "--metric"], Err("--metric needs a value")),
            (&["a", "b"], Err("unexpected b")),
            (&["--wide", "x"], Err("unexpected --wide")),
            (&["-x"], Err("unexpected -x")),
        ];
        for (args, want) in cases {
            let got = arguments(args.iter().map(|&arg| arg.to_owned()));
            let ok = match (&got, &want) {
                (Ok(got), Ok(want)) => {
                    got.as_ref().map(|(options, path)| (options, path.as_str()))
                        == want.as_ref().map(|(options, path)| (options, *path))
                }
                (Err(got), Err(want)) => got.starts_with(want) && got.ends_with(USAGE),
                _ => false,
            };
            assert!(ok, "{args:?}: {got:?}");
        }
    }
}
