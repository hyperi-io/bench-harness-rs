// Project:   bench-harness
// File:      crates/bench-harness/src/sys.rs
// Purpose:   The Linux calls the harness makes: CPU affinity and the instruction counter
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Every call is safe: rustix wraps the affinity calls and perf-event the counter. Off Linux each
//! one fails with `Unsupported`, so a run there goes ahead unpinned and records no row.

/// The extended-type bits of a counter's config: a hybrid host's PMU type sits above bit 31.
const PMU_TYPE_SHIFT: u32 = 32;

/// The PMU type in a `/sys/bus/event_source/devices/cpu_core/type` text, `None` where the host has
/// no such PMU or the text isn't a number.
pub fn pmu_type(text: Option<&str>) -> Option<u32> {
    text?.trim().parse().ok()
}

/// The high bits of a counter's config that name the PMU, 0 on a host with one core type.
pub fn pmu_config_bits(pmu: Option<u32>) -> u64 {
    pmu.map_or(0, |pmu| u64::from(pmu) << PMU_TYPE_SHIFT)
}

#[cfg(target_os = "linux")]
mod imp {
    use std::io;

    use perf_event::Builder;
    use perf_event::events::Hardware;
    use rustix::io::Errno;
    use rustix::thread::{CpuSet, Pid, gettid, sched_getaffinity, sched_getcpu, sched_setaffinity};

    /// The CPU this thread is running on now.
    pub fn current_cpu() -> usize {
        sched_getcpu()
    }

    /// Whether `e` says the thread whose file was read has exited: no such file, or no such process.
    pub fn thread_gone(e: &io::Error) -> bool {
        e.kind() == io::ErrorKind::NotFound || Errno::from_io_error(e) == Some(Errno::SRCH)
    }

    /// This thread's kernel thread id.
    pub fn current_tid() -> u32 {
        gettid().as_raw_pid().unsigned_abs()
    }

    fn pid(tid: Option<u32>) -> io::Result<Option<Pid>> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
        tid.map(|tid| {
            i32::try_from(tid)
                .ok()
                .and_then(Pid::from_raw)
                .ok_or_else(invalid)
        })
        .transpose()
    }

    /// Pin thread `tid`, or the calling thread, to `cpu` alone.
    pub fn pin(tid: Option<u32>, cpu: usize) -> io::Result<()> {
        if cpu >= CpuSet::MAX_CPU {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let mut set = CpuSet::new();
        set.set(cpu);
        sched_setaffinity(pid(tid)?, &set).map_err(io::Error::from)
    }

    /// The CPUs thread `tid`, or the calling thread, may run on, lowest first.
    pub fn affinity(tid: Option<u32>) -> io::Result<Vec<usize>> {
        let set = sched_getaffinity(pid(tid)?)?;
        Ok((0..CpuSet::MAX_CPU)
            .filter(|&cpu| set.is_set(cpu))
            .collect())
    }

    fn open(tid: u32, pmu_bits: u64) -> io::Result<perf_event::Counter> {
        let pid = i32::try_from(tid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let mut builder = Builder::new()
            .kind(Hardware::INSTRUCTIONS)
            .observe_pid(pid)
            .any_cpu();
        builder.inherit(true).exclude_kernel(true).exclude_hv(true);
        builder.attrs_mut().config |= pmu_bits;
        builder.build()
    }

    /// The user-space instructions the threads `tids` retire while `f` runs: one counter a thread,
    /// `inherit` set, cpu -1, enabled just before `f` and disabled just after, then summed.
    ///
    /// The `driver`'s counter is enabled last and disabled first, so the calls that switch the others
    /// stay out of the count of the thread that runs `f`.
    pub fn count_instructions(
        tids: &[u32],
        driver: u32,
        pmu_bits: u64,
        f: impl FnOnce(),
    ) -> io::Result<u64> {
        let mut counters = Vec::with_capacity(tids.len());
        for &tid in tids {
            let counter = open(tid, pmu_bits)
                .map_err(|e| io::Error::new(e.kind(), format!("thread {tid}: {e}")))?;
            counters.push((tid, counter));
        }
        counters.sort_by_key(|(tid, _)| *tid == driver);
        for (_, counter) in &mut counters {
            counter.enable()?;
        }
        f();
        for (_, counter) in counters.iter_mut().rev() {
            counter.disable()?;
        }
        let mut total = 0_u64;
        for (tid, counter) in &mut counters {
            let read = counter.read_count_and_time()?;
            if read.time_running < read.time_enabled {
                return Err(io::Error::other(format!(
                    "thread {tid}: the counter ran {} of {} ns, so its count is partial",
                    read.time_running, read.time_enabled
                )));
            }
            total += read.count;
        }
        Ok(total)
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::io;

    fn unsupported<T>() -> io::Result<T> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    pub fn thread_gone(e: &io::Error) -> bool {
        e.kind() == io::ErrorKind::NotFound
    }

    pub const fn current_cpu() -> usize {
        0
    }

    pub const fn current_tid() -> u32 {
        0
    }

    pub fn pin(_tid: Option<u32>, _cpu: usize) -> io::Result<()> {
        unsupported()
    }

    pub fn affinity(_tid: Option<u32>) -> io::Result<Vec<usize>> {
        unsupported()
    }

    pub fn count_instructions(
        _tids: &[u32],
        _driver: u32,
        _pmu_bits: u64,
        _f: impl FnOnce(),
    ) -> io::Result<u64> {
        unsupported()
    }
}

pub use imp::{affinity, count_instructions, current_cpu, current_tid, pin, thread_gone};
