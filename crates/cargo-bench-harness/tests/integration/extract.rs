// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/extract.rs
// Purpose:   Archive extraction: a plain tree written, every escaping path or link refused
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Archive extraction: a plain tree is written with fresh times, and every path or link that
//! escapes the directory is refused before anything lands outside it.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, SystemTime};

use cargo_bench_harness::bundle::extract::extract;
use tar::{Builder, EntryType, Header};

use crate::common::Scratch;

/// One archive entry.
enum Item {
    Dir(&'static str),
    File(&'static str, &'static str, u32),
    Link(&'static str, &'static str),
    Hard(&'static str, &'static str),
    Fifo(&'static str),
    /// git archive's pax comment holding the commit id.
    Global,
}

fn set(field: &mut [u8], text: &str) {
    field.fill(0);
    field[..text.len()].copy_from_slice(text.as_bytes());
}

/// A tar of `items`, names and link targets written as given, past the checks `tar`'s builder
/// would make, and every entry dated 1970.
fn archive(items: &[Item]) -> Vec<u8> {
    let mut builder = Builder::new(Vec::new());
    for item in items {
        let mut header = Header::new_ustar();
        header.set_mtime(0);
        header.set_mode(0o644);
        let (kind, name, data): (EntryType, &str, &[u8]) = match item {
            Item::Dir(name) => (EntryType::Directory, name, b""),
            Item::File(name, text, mode) => {
                header.set_mode(*mode);
                (EntryType::Regular, name, text.as_bytes())
            }
            Item::Link(name, target) | Item::Hard(name, target) => {
                set(&mut header.as_old_mut().linkname, target);
                let kind = if matches!(item, Item::Link(..)) {
                    EntryType::Symlink
                } else {
                    EntryType::Link
                };
                (kind, name, b"")
            }
            Item::Fifo(name) => (EntryType::Fifo, name, b""),
            Item::Global => (
                EntryType::XGlobalHeader,
                "pax_global_header",
                b"52 comment=0123456789012345678901234567890123456789\n",
            ),
        };
        set(&mut header.as_old_mut().name, name);
        header.set_entry_type(kind);
        header.set_size(data.len() as u64);
        header.set_cksum();
        builder.append(&header, data).unwrap();
    }
    builder.into_inner().unwrap()
}

#[test]
fn a_plain_tree_is_written_with_fresh_times() {
    let scratch = Scratch::new("extract-plain");
    let dest = scratch.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let tar = archive(&[
        Item::Global,
        Item::Dir("src/"),
        Item::File("src/lib.rs", "pub fn f() {}\n", 0o664),
        Item::File("run.sh", "#!/bin/sh\n", 0o775),
        Item::Link("lib", "src/lib.rs"),
        Item::Link("code", "src"),
        Item::File("code/more.rs", "more\n", 0o644),
        Item::Hard("again.rs", "src/lib.rs"),
    ]);
    extract(&mut tar.as_slice(), &dest).unwrap();
    assert_eq!(
        fs::read_to_string(dest.join("lib")).unwrap(),
        "pub fn f() {}\n"
    );
    assert_eq!(
        fs::read_to_string(dest.join("again.rs")).unwrap(),
        "pub fn f() {}\n"
    );
    assert_eq!(
        fs::read_to_string(dest.join("src/more.rs")).unwrap(),
        "more\n"
    );
    let mode = |name: &str| fs::metadata(dest.join(name)).unwrap().permissions().mode() & 0o111;
    assert_ne!(mode("run.sh"), 0);
    assert_eq!(mode("src/lib.rs"), 0);
    assert!(!dest.join("pax_global_header").exists());
    let written = fs::metadata(dest.join("src/lib.rs"))
        .unwrap()
        .modified()
        .unwrap();
    let an_hour_ago = SystemTime::now() - Duration::from_secs(3600);
    assert!(written > an_hour_ago, "kept the archive's 1970 time");
}

#[test]
fn a_path_or_link_out_of_the_tree_is_refused() {
    let cases: [(&str, &[Item], &str); 11] = [
        (
            "dot-dot-path",
            &[Item::File("../evil", "x", 0o644)],
            "../evil: absolute, or holds ..",
        ),
        (
            "absolute-path",
            &[Item::File("/evil", "x", 0o644)],
            "/evil: absolute, or holds ..",
        ),
        (
            "link-escape",
            &[Item::Link("l", "../../evil")],
            "l: a link to ../../evil, which leads out of the tree",
        ),
        (
            "absolute-link",
            &[Item::Link("l", "/etc/passwd")],
            "l: a link to the absolute path /etc/passwd",
        ),
        (
            "chained-link",
            &[Item::Link("a", "."), Item::Link("b", "a/..")],
            "b: a link to a/.., which leads out of the tree",
        ),
        (
            "chained-through-a-dir",
            &[
                Item::Dir("sub/"),
                Item::Link("d", "sub"),
                Item::Link("e", "d/../.."),
            ],
            "e: a link to d/../.., which leads out of the tree",
        ),
        (
            "link-climbing-past-the-root",
            &[
                Item::Dir("sub/"),
                Item::File("sub/f", "x", 0o644),
                Item::Link("l", "sub/../../evil"),
            ],
            "l: a link to sub/../../evil, which leads out of the tree",
        ),
        (
            "hard-link-escape",
            &[Item::Hard("h", "../evil")],
            "h: a hard link to ../evil",
        ),
        (
            "hard-link-to-nothing",
            &[Item::Hard("h", "gone")],
            "h: a hard link to gone, which isn't a file",
        ),
        ("a-fifo", &[Item::Fifo("pipe")], "pipe: a Fifo entry"),
        (
            "a-link-loop",
            &[
                Item::Link("a", "b"),
                Item::Link("b", "a"),
                Item::File("a/x", "x", 0o644),
            ],
            "a/x: follows a symlink loop",
        ),
    ];
    for (name, items, why) in cases {
        let scratch = Scratch::new(&format!("extract-{name}"));
        let dest = scratch.join("deep/dest");
        fs::create_dir_all(&dest).unwrap();
        let message = extract(&mut archive(items).as_slice(), &dest).expect_err(name);
        assert!(message.starts_with(why), "{name}: {message}");
        for outside in ["evil", "deep/evil"] {
            assert!(!scratch.join(outside).exists(), "{name} wrote {outside}");
        }
    }
}
