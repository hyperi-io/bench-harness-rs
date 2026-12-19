# Reports

A run writes `inventory` rows beside the bench and appends `observed` rows to `BENCH_ROWS_FILE`. Stdout carries no row. The `bench-report` command is the opt-in on top. It reads `result` rows, which a runner builds from the observed rows and Gungraun's counts, and skips the other two kinds. A result row has `id`, `metric`, `unit` and `value`, the metric for one operation, and no `record` field or `record` set to `result`.

```sh
cargo run -p bench-harness --bin bench-report -- --table ab --format html --page rows.jsonl
```

| Table | One line for |
|---|---|
| `--table values` | each arm, with each metric's value and noise floor |
| `--table ab` | each row with a `before` base, and its change and range |
| `--table versus` | each job, as the geometric mean of the ratios |

`--table ab` adds the workload's control and a regression and win verdict for each row. `--table versus` compares each job against what a developer would otherwise use.

`--format html` writes a fragment to embed, and `--page` makes it a whole page. `-` reads stdin, and input over 64 MiB is refused. The `report` module docs list the fields each table reads, and `report::render` does the same from Rust.

See [what a run checks](checks.md) and [running it](running.md).
