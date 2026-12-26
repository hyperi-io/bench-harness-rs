# Getting started

You'll write a small function, make it cheaper, and have `cargo bench-harness` tell you how many instructions the change saved. Then you'll turn it into a bench that also fails when the function gives a wrong answer.

## 1. Install it

You need Linux, git, `perf`, a machine with two CPU cores, and Rust no older than the `rust-version` in [Cargo.toml](../Cargo.toml).

```sh
cargo install --locked cargo-bench-harness
perf stat -e instructions:u true
```

`perf` should print a count of instructions. If it has no permission, run `sudo sysctl kernel.perf_event_paranoid=2`. If it says `<not supported>`, the machine has no instruction counter, which is common on a virtual machine. Use another machine.

- With one core, add `--pin 0` in step 3.
- If a run can't open `/run/lock/bench-harness.lock`, set `BENCH_HARNESS_LOCK` to a file you can write.

<details>
<summary>For an agent</summary>

`cargo bench-harness --help` lists the subcommands and the [exit codes](#exit-codes). Exit 4 means perf may not count, so ask the user to run the `sysctl` line.

</details>

## 2. Write the function and a way to run it

Start outside any git repository so that `cargo new` makes one for the crate. Steps 2 to 4 and 6 need it.

```sh
cargo new --lib fields
cd fields
mkdir examples
```

Put the function in `src/lib.rs`.

```rust
/// The number of space-separated fields in a line.
pub fn count(line: &str) -> usize {
    line.split(' ').count()
}
```

Put the program that runs it in `examples/instr_fields.rs`.

```rust
use std::hint::black_box;

const LINE: &str = "GET /index.html 200 512 0.003 curl/8.5";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (arm, n): (fn() -> usize, &str) = match args[..] {
        ["list"] => return println!("count chars"),
        ["count", n] => (|| fields::count(black_box(LINE)), n),
        ["chars", n] => (|| black_box(LINE).chars().count(), n),
        _ => panic!("usage: instr_fields list, or instr_fields ARM N"),
    };
    for _ in 0..n.parse::<u64>().expect("N is a number") {
        black_box(arm());
    }
}
```

Each thing you measure is an arm. The program prints its arms for `list`, and runs one arm N times for `ARM N`. The `count` arm runs your function. The `chars` arm runs code you won't touch, so its count should stay put.

Commit it, because the next step compares your change with a commit.

```sh
git add -A
git commit -m "count fields with split"
```

<details>
<summary>For an agent</summary>

Keep the arm's lookup outside the loop, and pass inputs and results through `black_box`. Without it the compiler can drop the work, and the count reads near 0.

</details>

## 3. Compare a change with the last commit

Change the function in `src/lib.rs` to count the spaces instead.

```rust
/// The number of space-separated fields in a line.
pub fn count(line: &str) -> usize {
    line.bytes().filter(|byte| *byte == b' ').count() + 1
}
```

```sh
cargo bench-harness micro ab instr_fields --base HEAD
```

It builds the commit and your working tree, runs each arm on both, and prints a table that ends with a row for each. A is the commit and B is your change, in instructions for one iteration.

```text
| Arm | A | B | Change | Noise floor | Verdict |
| --- | --- | --- | --- | --- | --- |
| count | 474.0 | 221.0 | -53.377% | 0.010% | pass, win unproven (no build floor) |
| chars | 146.0 | 146.0 | -0.000% | 0.010% | pass |
```

The function runs less than half the instructions it did, and `chars` stayed within the noise. Your figures will differ with the compiler and the CPU. The noise floor is how far repeated runs of one build disagree.

The win is unproven because building the same code twice can move a count too. Step 4 measures that. Leave the change uncommitted.

<details>
<summary>For an agent</summary>

Output is JSON when stdout isn't a terminal, and `-o text` prints the table. Exit 0 means the run finished, whatever its verdicts say, so read `verdict` on each arm. Run `--control` in place of `--base HEAD` to build your working tree twice. It exits 1 if the second build moves past the noise floor.

</details>

## 4. Check the answer as well

Step 3 counts the work whether or not the answer is right. A bench on the `bench-harness` crate checks the answer on every run.

```sh
cargo add --dev bench-harness
mkdir benches
```

Add the bench to the end of `Cargo.toml`.

```toml
[[bench]]
name = "instr"
harness = false
```

Put the bench in `benches/instr.rs`.

<details open>
<summary>benches/instr.rs</summary>

```rust
use std::hint::black_box;
use std::path::Path;

use bench_harness::{Allocator, Arm, Case, Done, case, config, gungraun, run, select, teardown};
use gungraun::{library_benchmark, library_benchmark_group, main};

const LINE: &str = "GET /index.html 200 512 0.003 curl/8.5";

fn arm(name: &str, answer: fn() -> usize) -> Arm {
    Arm::new(name, 1_000_000, move || {
        select(LINE.as_bytes());
        Box::new(move |_| answer() as u64)
    })
    .interference_sensitive(false)
}

fn arms() -> Vec<Arm> {
    vec![
        arm("count", || fields::count(black_box(LINE))).expect(6),
        arm("chars", || black_box(LINE).chars().count())
            .expect(38)
            .control(),
    ]
}

fn setup(name: &str) -> Case {
    case("fields", &arms(), name)
}

#[library_benchmark(setup = setup, teardown = teardown)]
#[bench::count("count")]
#[bench::chars("chars")]
fn line(arm: Case) -> Done {
    black_box(run(arm))
}

library_benchmark_group!(name = app, benchmarks = [line]);
main!(
    config = config(
        Allocator::glibc(),
        "instr::app",
        &[("fields", "line", arms())],
        Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/benches")),
    ),
    library_benchmark_groups = app
);
```

</details>

- `expect` is the answer one iteration should give. Get it from somewhere other than your function. Here `printf '%s' 'GET /index.html 200 512 0.003 curl/8.5' | wc -wm` says 6 words and 38 characters.
- `1_000_000` is how many times a run calls the function. Pick a number that takes each arm past 100 million instructions, so the cost of starting up is too small to see.
- `select` records the input, so both sides are known to read the same line.
- `control` marks the arm your change shouldn't move. If it moves past its noise floor, gets no steady reading or is the control on one side alone, every arm is `inconclusive`.
- `interference_sensitive(false)` is for code on one thread with no timer or retry loop, because other work on the machine can't change its count. Leave it out for any other code, and raise the 1,000,000 until the arm runs for 4 seconds.

Tell `cargo bench-harness` where the bench is and which Cargo profile to build it with, in a file named `bench-harness.yaml`.

```yaml
bench:
  version: 1
  profile: bench
  sources:
  - kind: gungraun
    package: fields
    target: instr
```

Commit the bench and leave your change to `src/lib.rs` out of it, because both sides need the bench. Then compare them.

```sh
git add Cargo.* benches bench-harness.yaml
git commit -m "bench the field count"
cargo bench-harness ab --base HEAD --no-host-check --build-floor
```

The `fields/count` row says `win`. `--build-floor` builds the commit twice more to see how far a rebuild alone moves each arm, and your change saved more than that.

Both sides are built at one path and run from paths of one length, because a path's length moves a count. One build read from two paths moved 41 of 79 arms by more than 0.01%, the worst by 2.120%.

Now break the function. Delete the `+ 1` in `src/lib.rs` and compare again.

```sh
cargo bench-harness ab --base HEAD --no-host-check
```

The run stops, because the answer is wrong.

```text
count: digest 5000000, fixture expects 6 x N = 6000000
```

`--no-host-check` suits a desktop. Leave it off on a machine doing nothing else, and the run first waits for the load to fall, warms two CPUs and pins to them.

<details>
<summary>For an agent</summary>

Never copy `expect` from the arm's own output, because a wrong answer then passes. An arm with no answer yet takes `.digest_pending()`, and the run lists it as unchecked. Each run writes its reads, verdicts and table under `target/bench-harness/ab/runs/`.

</details>

## 5. Read the verdict

A run reads the two sides in pairs, and the verdict comes from every pair, never an average.

| Verdict | Every pair | What to do |
| --- | --- | --- |
| `win` | fell by more than both floors | Keep it |
| `pass, win unproven` | fell, with no build floor read | Add `--build-floor` |
| `pass` | rose by less than 2%, or fell a little | Keep it |
| `owner's call` | rose by 2% or more | Decide if it's worth the cost |
| `rework` | rose by 5% or more | Fix it or drop it |
| `neutral` | moved less than a rebuild does | Count it as no change |
| `unsettled` | landed in the verdict it names, in doubt | Fix the reason in brackets and run again |
| `inconclusive` | can't settle it, for the reason in brackets | Fix that and run again |
| `incomparable` | did different work | Compare sides with the same bench |
| `failed` | a required arm or a read is missing | Put it back |

A verdict ending `(rustc differs, owner's disposition)` compares two sides that were built differently, so you decide if your change explains it. The same goes for the compile target, `RUSTFLAGS`, the profile's name, the `gungraun` version and the features each package builds with, and a warning gives both values. The settings inside a profile and the flags in `.cargo/config.toml` aren't compared, so keep them the same on both sides.

Under the table a line says the run is exploratory. Its noise floor comes from its own reads, so use a verdict to decide what to keep, and don't fail a CI build on one.

### Exit codes

The exit code says whether the run worked, and never whether your change was good.

| Code | What happened |
| --- | --- |
| 0 | The run finished, whatever its verdicts say |
| 1 | A build, an answer, an arm or a `--control` failed |
| 2 | The arguments are wrong |
| 3 | There's no such commit or bundle |
| 4 | `perf` may not count here |
| 5 | Another run kept the machine, or `--out` holds another bundle or files this command didn't make |

<details>
<summary>For an agent</summary>

Report a win only on the verdict `win`, with its change and floor. Never repeat a run to get a better verdict. Run again only on `inconclusive`, once its reason is fixed.

</details>

## 6. Find what moved

Install Valgrind and put the `+ 1` back. Check out the commit beside your working tree, build both with line numbers, and run the `count` arm in each under Cachegrind. If `CARGO_BUILD_BUILD_DIR` is set, unset it first, because the second build would reuse the first one's code.

```sh
export CARGO_PROFILE_RELEASE_DEBUG=line-tables-only
git worktree add ../fields-before HEAD
cargo build --release --example instr_fields --target-dir target/before --manifest-path ../fields-before/Cargo.toml
cargo build --release --example instr_fields --target-dir target/after
valgrind --tool=cachegrind --cachegrind-out-file=target/before.out target/before/release/examples/instr_fields count 10000
valgrind --tool=cachegrind --cachegrind-out-file=target/after.out target/after/release/examples/instr_fields count 10000
cg_annotate --diff --mod-filename='s/fields-before/fields/' target/before.out target/after.out
git worktree remove ../fields-before
```

`cg_annotate --diff` ranks the files and the functions that changed most, and shows no lines of a file you edited. Here `core::slice::memchr::memchr_aligned` has 97% of the saving. It's the search `split` ran for each space.

Use Cachegrind to find where the instructions went, and `ab` to say how many. Valgrind shows the program a plainer CPU, so code that picks its path by CPU can take another path here.

## What next

- [Measure on a quiet host](running.md#measure-on-another-host) while you keep working on this one.
- See [the environment variables a bench reads](running.md) and [every check it makes](checks.md).
