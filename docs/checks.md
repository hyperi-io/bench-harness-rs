# What a run checks

Gungraun counts the instructions a bench runs. bench-harness fails the run when it counted the wrong work or ran on the wrong CPUs.

Every iteration returns a digest of what it made. Teardown checks the run's sum against one committed digest times N, and a per-iteration fold catches digests that cancel out. An arm that does the wrong work fails, as long as its digest came from what the arm should make and not from the arm itself. An arm with no digest stops the run, unless it's marked `digest_pending()`. A pending arm runs unchecked and the run lists it.

Setup stays out of the count. Fixtures are read and plans built before counting starts, and the case is freed after it stops. A warm iteration runs first under the instruction counter, then the arm's reset, checked against a declared state digest.

An arm can name a sink-only arm built with `Arm::replay`, which replays one copied iteration of its calls. A mismatched pair fails before anything runs.

The affinity mask is cut to one logical CPU a physical core, and to P-cores on a hybrid host. The driver pins to the lowest CPU left, and every worker to the second once it calls `worker_started` or `loop_thread`. Each pin is read back, and every iteration of a thread with a slot notes its CPU, so a thread seen on another CPU fails the run. A mask that can't carry a measured run fails it when `BENCH_ROWS_FILE` is set, and otherwise the run goes ahead unpinned and says so once.

The threads setup starts are named, and teardown fails on any other thread or a reused thread id.

Noise is recorded, never a failure, and only with `BENCH_ROWS_FILE` set. Each observed row has the `/proc/stat` ticks of every pinned CPU and how busy its SMT sibling was across the run, and the host, CPU model and kernel it ran on. A perf-event counter reads the warm iteration on every thread, PMU-aware on hybrid hosts.

The proof bench (`benches/proof.rs`) shows setup and teardown stay outside the count: `setup_only::bare` and `setup_only::burnt` read within 256 instructions of each other. It also shows the thread set is what was declared.

An inventory row for each arm is written before anything runs, and an observed row after. The crate docs list the fields.

See [running it](running.md) and [reports](reports.md).
