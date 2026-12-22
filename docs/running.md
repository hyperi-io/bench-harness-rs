# Running it

Run a bench with `cargo bench --bench instr -- --default-tool=perf`, inside `taskset -c <cpus>` to pick the CPUs. An arm with worker threads needs two physical cores left after the cut to one logical CPU a core.

It runs on Linux only, because it reads affinity, `/proc`, `/sys` and perf events.

| Variable | Set by | What it does |
|---|---|---|
| `BENCH_ROWS_FILE` | you | Where observed rows go. Set, the run must pin |
| `BENCH_FIXTURES` | you, else `config` | The corpus directory (see below) |
| `BENCH_HARNESS_MEM_MB` | your runner | The job's memory in MiB. The slice cap is a quarter of it |
| `BENCH_N` | you | Replaces each warm arm's iteration count, for diagnosis |
| `BENCH_BUILD_CLASS` | you | The `build_class` rows have, `bench` by default |

With no `BENCH_FIXTURES`, the corpus is a `corpus` directory beside the executable, else the checkout under cargo. With no `BENCH_HARNESS_MEM_MB`, the slice cap is a quarter of the cgroup's `memory.max`, else of `MemAvailable`. With `BENCH_ROWS_FILE` set, a run that can't pin or read `/proc/stat` fails. Rows from a `BENCH_N` run are marked, and are never a gate result.

Under glibc malloc the counted process runs with `glibc.malloc.tcache_count=4096` and checks it did. `Allocator::Glibc { tcache }` sets another count.

## Measure on another host

A desktop is rarely quiet enough to time on. Build here, then measure the bundle on a host doing nothing else. Name the host in `~/.config/bench-harness/hosts.toml`.

```toml
[host.quiet]
ssh = "bench@quiet.example.com"
```

```sh
cargo bench-harness ab build --before main --out target/bundle
cargo bench-harness remote --host quiet -- ab run target/bundle
```

`remote` copies the bundle and its own binary over ssh, runs there and copies the result back into `target/bundle/runs`. The host needs `perf` and `rsync`, and no Rust.

A host's table takes three more keys. `role = "build"` lets it build too, where the default `bench` refuses to. `workdir` sets where jobs go, and `cpus` the CPUs a run there pins to.

See [what a run checks](checks.md) and [reports](reports.md).
