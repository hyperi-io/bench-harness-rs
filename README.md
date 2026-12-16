# bench-harness

Instruction-count benches you can trust, on top of [Gungraun](https://github.com/gungraun/gungraun).

Gungraun counts instructions. It doesn't check the bench did the work, that setup stayed out of the count, or that the CPU was quiet. bench-harness does, and fails the run when any of it is wrong.

It started as Derek's own Gungraun-based bench harness, was made generic across HyperI's Rust projects, and is now generic for any Rust project.

## What it adds over Gungraun

- Work proof by digest. Every iteration returns a digest of what it made, and teardown checks the run sum against one committed digest times N. A per-iteration fold catches digests that cancel out. An arm that does no work or the wrong work fails.
- Setup out of the count. Fixtures are read and plans built before counting starts, and the case is freed after it stops. A warm iteration under the instruction counter runs first, then the arm's reset, checked against a declared state digest.
- Checked pinning. The affinity mask is cut to one logical CPU a physical core, and on a hybrid host to P-cores, and the driver and worker threads are pinned to what's left. Each pin is read back, and every iteration notes its CPU, so a thread that moved fails the run.
- Thread checks. The threads setup starts are named, and teardown fails on any other thread, or a reused thread id.
- Noise per row. Each row has the `/proc/stat` ticks of every pinned CPU and its SMT sibling across the run, and the host, CPU model and kernel it ran on.
- A perf-event counter for the warm iteration on every thread, PMU-aware on hybrid hosts.
- The proof bench. `benches/proof.rs` shows teardown is outside the count, setup is outside the count (`setup_only::bare` and `setup_only::burnt` must read the same), and the thread set is what was declared.
- Structured rows. An inventory row an arm is written before anything runs, and an observed row an arm after. The crate docs list the fields.

## Linux only

Measured runs need Linux: affinity, `/proc`, `/sys` and perf events. Elsewhere it builds and runs unpinned, and records no rows.

## Using it

Take it by git rev in your bench crate's dev-dependencies, inside your own workspace so it resolves against your lockfile.

```toml
[dev-dependencies]
bench-harness = { git = "https://github.com/hyperi-io/bench-harness-rs", rev = "<sha>" }
```

A bench declares its arms, builds the one a bench id names in setup, and hands `run` to Gungraun:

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

Run it with `cargo bench --bench instr -- --default-tool=perf`, and inside `taskset -c <cpus>` to pick the CPUs. An arm with worker threads needs two physical cores left after the cut.

## Environment

| Variable | Set by | What it does |
|---|---|---|
| `BENCH_ROWS_FILE` | you | Where observed rows go. Set it and the run must pin and read `/proc/stat`. |
| `BENCH_FIXTURES` | you, else `config` | The corpus directory. Else a `corpus` directory beside the executable, else the checkout under cargo. |
| `BENCH_HARNESS_MEM_MB` | your runner | The memory granted to the job in MiB. The slice cap is a quarter of it, else of the cgroup's `memory.max`, else of `MemAvailable`. |
| `BENCH_N` | you | Replaces every arm's iteration count for a diagnosis run. Its rows are marked and are no gate result. |
| `BENCH_BUILD_CLASS` | you | The `build_class` rows carry, `bench` by default. |

Under glibc malloc the counted process runs with `glibc.malloc.tcache_count=4096` and checks it did. `Allocator::Glibc { tcache }` sets another count.

## Reports

The `BENCH_ROW` JSON lines are the standard output and don't change. The `bench-report` command is the opt-in: it reads `result` rows, the ones that have a metric's `value` for one operation, and prints markdown or HTML tables.

```sh
cargo run -p bench-harness --bin bench-report -- --table ab --format html --page rows.jsonl
```

- `--table values`: a line an arm, with each metric's value and noise floor.
- `--table ab`: each row with a `before` base, its change and range, the workload's control, and the regression and win verdicts.
- `--table versus`: each job against what a developer would otherwise use, as the geometric mean of the ratios.

`--format html` writes a fragment to embed, and `--page` makes it a whole page. `-` reads stdin, and input over 64 MiB is refused. The `report` module docs list the fields each table reads, and `report::render` does the same from Rust.

## Licence

Apache-2.0.
