# Changelog

Rendered by CI and committed back at the end of a release -- do not edit by
hand. Release notes also appear on the GitHub Releases page, one per tag.

## 0.1.0 (2026-12-19)

### Bug Fixes

* add an instruction-count harness on Gungraun ([0987e00](https://github.com/hyperi-io/bench-harness-rs/commit/0987e00d00a635d6a6d6a2ca2933805bde08663e))
* **ci:** build bench-report without the CPU floor ([1a5b2c2](https://github.com/hyperi-io/bench-harness-rs/commit/1a5b2c2a2f1b4fb5aa6f6bf398d3521d7a0788c5))
* **docs:** give the README a short opening ([0323709](https://github.com/hyperi-io/bench-harness-rs/commit/032370920910e4a8b3100b84bccd6a64eac4dea6))
* **report:** add Markdown and HTML bench reports ([ae9001d](https://github.com/hyperi-io/bench-harness-rs/commit/ae9001d8d898c4831ba697e2e6f2ecf3556c0035))

# Changelog

## Unreleased

- The `bench-report` command and the `report` module turn `result` rows into markdown or HTML tables: values a metric, an A/B against a base with verdicts, and a job-by-job table against the alternative. Running the command is the opt-in, and the `BENCH_ROW` output doesn't change.
- Started as Derek's own Gungraun-based bench harness, was made generic across HyperI's Rust projects, and is now generic for any Rust project.
