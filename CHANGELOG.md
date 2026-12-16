# Changelog

## Unreleased

- The `bench-report` command and the `report` module turn `result` rows into markdown or HTML tables: values a metric, an A/B against a base with verdicts, and a job-by-job table against the alternative. Running the command is the opt-in, and the `BENCH_ROW` output doesn't change.
- Started as Derek's own Gungraun-based bench harness, was made generic across HyperI's Rust projects, and is now generic for any Rust project.
