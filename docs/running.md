# Running it

Install `gungraun-runner` at the version of `gungraun` in your `Cargo.lock`. A bench refuses any other version.

```sh
cargo install --locked gungraun-runner --version "$(cargo pkgid gungraun | cut -d@ -f2)"
```

Run a bench with `cargo bench --bench instr -- --default-tool=perf`, inside `taskset -c <cpus>` to pick the CPUs. An arm with worker threads needs two physical cores left after the cut to one logical CPU a core.

It runs on Linux only, because it reads affinity, `/proc`, `/sys` and perf events.

| Variable | Set by | What it does |
|---|---|---|
| `BENCH_ROWS_FILE` | you | Where observed rows go. Set, the run must pin |
| `BENCH_FIXTURES` | you, else `config` | The corpus directory (see below) |
| `BENCH_HARNESS_MEM_MB` | your runner | The job's memory in MiB. The slice cap is a quarter of it |
| `BENCH_N` | you | Replaces each warm arm's iteration count, for diagnosis |
| `BENCH_BUILD_CLASS` | you | The `build_class` rows have, `bench` by default |

`cargo bench-harness ab` sets `BENCH_BUILD_CLASS` to the `bench:` block's `profile`.

With no `BENCH_FIXTURES`, the corpus is a `corpus` directory beside the executable, else the checkout under cargo. With no `BENCH_HARNESS_MEM_MB`, the slice cap is a quarter of the cgroup's `memory.max`, else of `MemAvailable`. With `BENCH_ROWS_FILE` set, a run that can't pin or read `/proc/stat` fails. Rows from a `BENCH_N` run are marked, and are never a gate result.

`cargo bench-harness` compares the Cargo workspace you run it in, which must be in the git repository you run from. The `bench:` block goes beside the workspace's `Cargo.toml` or at the top of the repository, and the workspace's block wins over the top's. Its `fixtures` and `build` paths are relative to its own file, and `run` starts in what `build` put in `BENCH_OUT`.

`cargo bench-harness` installs its own runner, and reads two more variables. It builds in new directories under `TMPDIR`, `/tmp` by default, runs each side from a copy there, and removes them when it ends. It stops if another account owns a `Cargo.toml`, cargo config or `rust-toolchain` file above `TMPDIR`. `micro ab` with nothing to compare against builds in the project's target directory instead. Set `TMPDIR` to a disk with room for a few release builds where `/tmp` is small or can't run programs. `BENCH_HARNESS_LOCK` is the file every run on the host takes turns on, `/run/lock/bench-harness.lock` by default.

Under glibc malloc the counted process runs with `glibc.malloc.tcache_count=4096` and checks it did. `Allocator::Glibc { tcache }` sets another count.

## Measure on another host

A desktop is rarely quiet enough to time on. Build here, then copy the bundle and the command to a host doing nothing else and measure there.

```sh
cargo bench-harness ab build --before main --out target/bundle
rsync -a --delete --exclude=/bundle/runs target/bundle ~/.cargo/bin/cargo-bench-harness quiet:bench/
ssh quiet bench/cargo-bench-harness ab run bench/bundle
rsync -a quiet:bench/bundle/runs target/bundle/
```

`--delete` takes away the sides of the last bundle you copied, because a bundle with sides of two builds doesn't open. The runs on the host stay.

The host needs `perf` and the same CPU architecture, and no Rust.

See [what a run checks](checks.md).
