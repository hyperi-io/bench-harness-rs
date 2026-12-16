// Project:   bench-harness
// File:      crates/bench-harness/src/bin/bench_report.rs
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
//!
//! A flag takes its value as the next argument or after `=`, and `--` ends the flags. Input over
//! 64 MiB is refused.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use bench_harness::report::{Format, Options, Table, render};

const USAGE: &str = "usage: bench-report [--table values|ab|versus] [--format md|html] [--page] \
                     [--metric NAME] [--subject NAME] [--title TEXT] <rows.jsonl|->";

/// Input past this many bytes is refused, far over any bench run's rows.
const MAX_INPUT: u64 = 64 << 20;

fn main() -> ExitCode {
    match run(std::env::args_os().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("bench-report: {problem}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: impl IntoIterator<Item = OsString>) -> Result<(), String> {
    let text = match arguments(args)? {
        Some((options, path)) => render(&read(&path)?, &options).map_err(|err| err.to_string())?,
        None => format!("{USAGE}\n"),
    };
    std::io::stdout()
        .lock()
        .write_all(text.as_bytes())
        .map_err(|err| format!("stdout: {err}"))
}

/// `problem`, then the usage line.
fn usage(problem: &str) -> String {
    format!("{problem}\n{USAGE}")
}

/// The options and the rows path, `None` for `--help`.
fn arguments(
    args: impl IntoIterator<Item = OsString>,
) -> Result<Option<(Options, PathBuf)>, String> {
    let mut args = args.into_iter();
    let mut options = Options::default();
    let (mut html, mut page, mut path, mut flags_ended) = (false, false, None, false);
    // Hand-parsed: seven flags don't justify a parser dependency.
    while let Some(arg) = args.next() {
        if flags_ended || arg == "-" || !arg.as_encoded_bytes().starts_with(b"-") {
            if path.is_some() {
                return Err(usage(&format!("unexpected {}", arg.display())));
            }
            path = Some(PathBuf::from(arg));
            continue;
        }
        if arg == "--" {
            flags_ended = true;
            continue;
        }
        let text = arg
            .to_str()
            .ok_or_else(|| usage(&format!("unexpected {}", arg.display())))?;
        let (flag, mut inline) = match text.split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_owned())),
            None => (text, None),
        };
        if inline.is_some() && matches!(flag, "-h" | "--help" | "--page") {
            return Err(usage(&format!("{flag} takes no value")));
        }
        let mut value = || -> Result<String, String> {
            if let Some(value) = inline.take() {
                return Ok(value);
            }
            let next = args
                .next()
                .ok_or_else(|| usage(&format!("{flag} needs a value")))?;
            if next.as_encoded_bytes().starts_with(b"--") {
                let next = next.display();
                return Err(usage(&format!("{flag} needs a value, not {next}")));
            }
            next.into_string()
                .map_err(|next| usage(&format!("{flag} needs UTF-8 text, not {}", next.display())))
        };
        match flag {
            "-h" | "--help" => return Ok(None),
            "--table" => {
                options.table = match value()?.as_str() {
                    "values" => Table::Values,
                    "ab" => Table::Ab,
                    "versus" => Table::Versus,
                    _ => return Err(usage("--table takes values, ab or versus")),
                }
            }
            "--format" => {
                html = match value()?.as_str() {
                    "md" => false,
                    "html" => true,
                    _ => return Err(usage("--format takes md or html")),
                }
            }
            "--page" => page = true,
            "--metric" => options.metric = Some(value()?),
            "--subject" => options.subject = Some(value()?),
            "--title" => options.title = Some(value()?),
            _ => return Err(usage(&format!("unexpected {flag}"))),
        }
    }
    options.format = match (html, page) {
        (false, false) => Format::Markdown,
        (false, true) => return Err(usage("--page needs --format html")),
        (true, false) => Format::HtmlFragment,
        (true, true) => Format::HtmlPage,
    };
    if options.subject.is_some() && options.table != Table::Versus {
        return Err(usage("--subject only applies to --table versus"));
    }
    let path = path.ok_or_else(|| usage("no rows file"))?;
    Ok(Some((options, path)))
}

/// The rows file, or stdin for `-`, refused past `MAX_INPUT` bytes.
fn read(path: &Path) -> Result<String, String> {
    let text = if path.as_os_str() == "-" {
        capped(std::io::stdin().lock(), MAX_INPUT)
    } else {
        std::fs::File::open(path)
            .map_err(|err| err.to_string())
            .and_then(|file| capped(file, MAX_INPUT))
    };
    text.map_err(|problem| format!("{}: {problem}", path.display()))
}

/// Everything `source` holds as UTF-8, or an error past `cap` bytes.
fn capped(source: impl Read, cap: u64) -> Result<String, String> {
    let mut bytes = Vec::new();
    source
        .take(cap.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| err.to_string())?;
    if bytes.len() as u64 > cap {
        return Err(format!("more than the {cap}-byte input cap"));
    }
    String::from_utf8(bytes).map_err(|err| format!("not UTF-8: {err}"))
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
        let cases: &[(&[&str], Want<'_>)] = &[
            (&["rows.jsonl"], Ok(Some((plain.clone(), "rows.jsonl")))),
            (&["-"], Ok(Some((plain.clone(), "-")))),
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
            (&["--format", "md", "x"], Ok(Some((plain.clone(), "x")))),
            (
                &["--table=ab", "--format=html", "--title=A=B", "x"],
                Ok(Some((
                    set(Table::Ab, Format::HtmlFragment, None, None, Some("A=B")),
                    "x",
                ))),
            ),
            (&["--", "-x"], Ok(Some((plain, "-x")))),
            (
                &["--metric", "-1", "x"],
                Ok(Some((
                    set(Table::Values, Format::Markdown, Some("-1"), None, None),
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
            (
                &["--metric", "--format", "html", "x"],
                Err("--metric needs a value, not --format"),
            ),
            (&["a", "b"], Err("unexpected b")),
            (&["--", "a", "b"], Err("unexpected b")),
            (&["--wide", "x"], Err("unexpected --wide")),
            (&["-x"], Err("unexpected -x")),
            (&["--page=yes", "x"], Err("--page takes no value")),
            (
                &["--subject", "s", "x"],
                Err("--subject only applies to --table versus"),
            ),
        ];
        for (args, want) in cases {
            let got = arguments(args.iter().map(OsString::from));
            let ok = match (&got, want) {
                (Ok(got), Ok(want)) => {
                    got.as_ref()
                        .map(|(options, path)| (options, path.as_path()))
                        == want
                            .as_ref()
                            .map(|(options, path)| (options, Path::new(path)))
                }
                (Err(got), Err(want)) => got.starts_with(want) && got.ends_with(USAGE),
                _ => false,
            };
            assert!(ok, "{args:?}: {got:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_path_needs_no_utf8() {
        use std::os::unix::ffi::OsStringExt;
        let path = OsString::from_vec(vec![b'r', 0xff]);
        let got = arguments([path.clone()]);
        assert_eq!(got, Ok(Some((Options::default(), PathBuf::from(path)))));
    }

    #[test]
    fn input_past_the_cap_is_refused() {
        let cases: [(&[u8], Result<&str, &str>); 4] = [
            (b"", Ok("")),
            (b"abc", Ok("abc")),
            (b"abcd", Err("more than the 3-byte input cap")),
            (&[b'a', 0xff], Err("not UTF-8: ")),
        ];
        for (input, want) in cases {
            let got = capped(input, 3);
            let ok = match (&got, want) {
                (Ok(got), Ok(want)) => got == want,
                (Err(got), Err(want)) => got.starts_with(want),
                _ => false,
            };
            assert!(ok, "{input:?}: {got:?}");
        }
    }
}
