// Project:   bench-harness
// File:      crates/bench-harness/src/threads.rs
// Purpose:   The process's threads, named and told apart from a later thread on the same id
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! A thread is its id and its start time, because the kernel reuses ids.

use std::collections::BTreeMap;
use std::path::Path;

use crate::sys;

/// A thread: its name, and the start time that tells it from a later thread that reuses its id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Task {
    pub(crate) name: String,
    pub(crate) start: u64,
}

/// The process's threads by thread id.
pub type Tasks = BTreeMap<u32, Task>;

/// A thread's start time in `/proc/<pid>/task/<tid>/stat`: the 20th whitespace-separated field after
/// the last `)`, which is field 22 overall. The name in field 2 can hold spaces and brackets, so
/// counting from the first `)` or from the front would land on the wrong field.
pub fn start_time(stat: &str) -> Option<u64> {
    let (_, after) = stat.rsplit_once(')')?;
    after.split_whitespace().nth(19)?.parse().ok()
}

/// A `/proc/self/task/<tid>` file's text, `None` once the thread has exited between the directory
/// listing and the read.
///
/// # Panics
///
/// On any other read error.
pub fn read_task_file(path: &Path) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if sys::thread_gone(&e) => None,
        Err(e) => panic!("{}: {e}", path.display()),
    }
}

/// The threads of this process, each with its name and start time. A thread that exits while the
/// listing is read isn't in it.
pub fn tasks() -> Tasks {
    let dir = std::fs::read_dir("/proc/self/task").expect("/proc/self/task");
    dir.filter_map(|entry| {
        let entry = entry.expect("a /proc/self/task entry");
        let tid: u32 = entry
            .file_name()
            .to_string_lossy()
            .parse()
            .expect("a thread id");
        let name = read_task_file(&entry.path().join("comm"))?;
        let stat = read_task_file(&entry.path().join("stat"))?;
        let Some(began) = start_time(&stat) else {
            panic!("thread {tid}: no start time in its stat {stat:?}");
        };
        let name = name.trim().to_owned();
        Some((tid, Task { name, start: began }))
    })
    .collect()
}

/// Each thread's id and start time, which together tell a thread from a later one that reuses its id.
pub fn identities(tasks: &Tasks) -> Vec<(u32, u64)> {
    tasks.iter().map(|(tid, task)| (*tid, task.start)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::case::run;
    use crate::teardown::verify;
    use crate::testkit::{built, task};

    #[test]
    fn a_start_time_is_the_20th_field_after_the_last_bracket() {
        let stat = |name: &str, start: &str| {
            format!(
                "123 ({name}) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 {start} 21 22 23\n"
            )
        };
        for name in [
            "bash",
            "tokio runtime",
            "a) (b c",
            "x)y",
            "(",
            ")",
            "a b) S 9 9 9 (",
        ] {
            assert_eq!(start_time(&stat(name, "777")), Some(777), "{name:?}");
        }
        for bad in [
            "",
            "123 bash S 1 2 3",
            "123 (bash) S 1 2 3",
            "123 (bash) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18",
            stat("bash", "later").as_str(),
            stat("bash", "-1").as_str(),
        ] {
            assert_eq!(start_time(bad), None, "{bad:?}");
        }
        let (reused, same) = (
            BTreeMap::from([(7_u32, task("w", 100))]),
            BTreeMap::from([(7_u32, task("renamed", 100))]),
        );
        assert_eq!(identities(&reused), identities(&same));
        assert_ne!(
            identities(&reused),
            identities(&BTreeMap::from([(7_u32, task("w", 101))]))
        );
        let done = run(built("pooled", &["w-a", "w-b"]));
        let mut now = done.case.tasks.clone();
        verify(&done, &now, None).expect("the same threads");
        now.get_mut(&1).expect("thread 1").start += 1;
        let why = verify(&done, &now, None).expect_err("a reused thread id");
        assert!(why.contains("at teardown"), "{why}");
    }

    #[test]
    fn a_thread_that_exits_during_the_listing_read_is_skipped() {
        assert!(sys::thread_gone(&std::io::Error::from(
            std::io::ErrorKind::NotFound
        )));
        #[cfg(target_os = "linux")]
        assert!(sys::thread_gone(&std::io::Error::from(
            rustix::io::Errno::SRCH
        )));
        assert!(!sys::thread_gone(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
        assert_eq!(
            read_task_file(Path::new("/proc/self/task/4294967295/stat")),
            None
        );
        let directory = std::panic::catch_unwind(|| read_task_file(Path::new("/proc/self/task")));
        assert!(directory.is_err(), "a read error that isn't an exit fails");
        let churn = std::thread::spawn(|| {
            for _ in 0..300 {
                std::thread::spawn(|| {}).join().ok();
            }
        });
        for _ in 0..300 {
            assert!(tasks().contains_key(&sys::current_tid()));
        }
        churn.join().expect("the churn ends");
    }
}
