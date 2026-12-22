# bench-harness

Instruction-count bench harness for Rust, on Gungraun. A run fails when it measured the wrong work or the wrong CPU.

[![Build Status](https://github.com/hyperi-io/bench-harness-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/hyperi-io/bench-harness-rs/actions)
[![License](https://img.shields.io/badge/license-Apache--2.0-green)](https://www.apache.org/licenses/LICENSE-2.0)

[Gungraun](https://github.com/gungraun/gungraun) counts instructions. bench-harness makes sure it counted the work you meant.

- Each run checks its work against a committed digest.
- Setup stays out of the count.
- Threads are pinned, and a stray or moved thread fails the run.
- Each row records how noisy the CPU was.

More on [what a run checks](docs/checks.md).

bench-harness started as Derek's own Gungraun-based bench harness, was made generic across HyperI's Rust projects, and is now generic for any Rust project.

Gungraun (iai-callgrind before its rename) has been Derek's go-to bench tool for years. A big thank you to [its maintainers](https://github.com/gungraun/gungraun).

## Using it

Take it by git rev in your bench crate's dev-dependencies, inside your own workspace so it resolves against your lockfile.

```toml
[dev-dependencies]
bench-harness = { git = "https://github.com/hyperi-io/bench-harness-rs", rev = "<sha>" }
```

A bench declares its arms, builds the one a bench id names in setup, and hands `run` to Gungraun. Take each digest from an independent source, such as the reference tool's output. For a complete bench you can run, see [the proof bench](crates/bench-harness/benches/proof.rs).

```rust
use bench_harness::{Allocator, Arm, Case, Done, case, config, gungraun, run, select, teardown};
use gungraun::{library_benchmark, library_benchmark_group, main};

fn arms() -> Vec<Arm> {
    vec![Arm::new("parse", 10_000, || {
        let input = bench_harness::fixture("lines.txt");
        select(&input);
        Box::new(move |_| my_crate::parse(&input).digest())
    })
    .expect(0x1234_5678)
    .control()]
}

fn setup(name: &str) -> Case {
    case("W1", &arms(), name)
}

#[library_benchmark(setup = setup, teardown = teardown)]
#[bench::parse("parse")]
fn w1(arm: Case) -> Done {
    std::hint::black_box(run(arm))
}

library_benchmark_group!(name = app, benchmarks = [w1]);
main!(
    config = config(
        Allocator::glibc(),
        "instr::app",
        &[("W1", "w1", arms())],
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/corpus")),
    ),
    library_benchmark_groups = app
);
```

Run it with `cargo bench --bench instr -- --default-tool=perf`, inside `taskset -c <cpus>` to pick the CPUs. It runs on Linux only.

More on [running it](docs/running.md), its environment variables included.

## Comparing two versions

`cargo bench-harness` builds a commit and your working tree, runs both on the same CPUs and gives each arm a verdict.

```sh
cargo install --locked --git https://github.com/hyperi-io/bench-harness-rs cargo-bench-harness
cargo bench-harness ab --base main
```

New to it? [Getting started](docs/getting-started.md) goes from an empty project to a first verdict.

## Reports

The `bench-report` command turns `result` rows, a metric's value for one operation, into Markdown or HTML tables. It prints each arm's values, an A/B against a base, or each job against what you'd otherwise use. More on [reports](docs/reports.md).

## Docs and help

- [Getting started](docs/getting-started.md)
- [What a run checks](docs/checks.md)
- [Running it](docs/running.md)
- [Reports](docs/reports.md)
- Every field a row has is in the crate docs (`cargo doc -p bench-harness --open`).

Questions and bugs go to [the issues](https://github.com/hyperi-io/bench-harness-rs/issues). [CONTRIBUTING.md](CONTRIBUTING.md) covers pull requests.

bench-harness is [Apache-2.0](LICENSE).
