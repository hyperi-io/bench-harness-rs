// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/remote/config.rs
// Purpose:   The hosts file remote reads
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The hosts file `remote` reads: `-c FILE`, else `$XDG_CONFIG_HOME/bench-harness/hosts.toml`, else
//! `~/.config/bench-harness/hosts.toml`. Each `[host.NAME]` table names a host:
//!
//! ```toml
//! [host.quiet]
//! ssh = "bench-quiet"          # an ssh destination or a ~/.ssh/config alias
//! role = "bench"               # bench or build, bench when left out
//! workdir = "~/.cache/bench-harness"
//! cpus = "auto"                # or a CPU list, which a run there pins to unless it names one
//! ```

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use toml::{Table, Value};

use crate::host::{self, CpuChoice};

/// The directory a host's jobs stage under when its table names none.
pub const WORKDIR: &str = "~/.cache/bench-harness";
/// The keys a host's table takes.
const KEYS: [&str; 4] = ["ssh", "role", "workdir", "cpus"];

/// What a host is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Measuring only: it refuses a build.
    Bench,
    /// Building, and measuring too.
    Build,
}

impl Role {
    /// The name the hosts file gives it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bench => "bench",
            Self::Build => "build",
        }
    }
}

/// One host from the hosts file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostConfig {
    /// Its name in the file.
    pub name: String,
    /// The ssh destination.
    pub ssh: String,
    /// What it's for.
    pub role: Role,
    /// Where its jobs stage, `~/` for its home.
    pub workdir: String,
    /// The CPUs a run there pins to unless it names its own.
    pub cpus: CpuChoice,
}

/// Why a host can't be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// The file, or the host in it, isn't there.
    NotFound(String),
    /// The file doesn't parse, or the host's table is wrong.
    Invalid(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(why) | Self::Invalid(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for ConfigError {}

/// The hosts file: `flag`, else `hosts.toml` under `xdg`'s `bench-harness`, else under `home`'s
/// `.config/bench-harness`. An empty or relative `xdg` doesn't count, as the XDG spec says.
#[must_use]
pub fn path(flag: Option<&Path>, xdg: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(flag) = flag {
        return Some(flag.to_path_buf());
    }
    let config = xdg
        .filter(|dir| dir.is_absolute())
        .map(Path::to_path_buf)
        .or_else(|| home.map(|home| home.join(".config")))?;
    Some(config.join("bench-harness").join("hosts.toml"))
}

/// The host `name` from the hosts file at `file`.
///
/// # Errors
///
/// The file or the host isn't there, or the file or the host's table is wrong.
pub fn load(file: &Path, name: &str) -> Result<HostConfig, ConfigError> {
    let text = fs::read_to_string(file)
        .map_err(|why| ConfigError::NotFound(format!("{}: {why}", file.display())))?;
    host(&text, &file.display().to_string(), name)
}

/// The host `name` from `text`, a hosts file `shown` names in messages.
///
/// # Errors
///
/// The host isn't there, or the text or the host's table is wrong.
pub fn host(text: &str, shown: &str, name: &str) -> Result<HostConfig, ConfigError> {
    let invalid = |why: String| ConfigError::Invalid(format!("{shown}: {why}"));
    let table: Table = text.parse().map_err(|why| invalid(format!("{why}")))?;
    if let Some(other) = table.keys().find(|key| *key != "host") {
        return Err(invalid(format!(
            "[{other}] isn't a table it reads, only [host.NAME]"
        )));
    }
    let hosts = match table.get("host") {
        None => Table::new(),
        Some(Value::Table(hosts)) => hosts.clone(),
        Some(_) => return Err(invalid("host isn't a table".to_owned())),
    };
    let Some(entry) = hosts.get(name) else {
        let names: Vec<&str> = hosts.keys().map(String::as_str).collect();
        return Err(ConfigError::NotFound(format!(
            "{shown} has no host {name}, it has {}",
            if names.is_empty() {
                "none".to_owned()
            } else {
                names.join(", ")
            }
        )));
    };
    let Value::Table(entry) = entry else {
        return Err(invalid(format!("host.{name} isn't a table")));
    };
    if let Some(key) = entry.keys().find(|key| !KEYS.contains(&key.as_str())) {
        return Err(invalid(format!(
            "[host.{name}] has {key}, and it takes {}",
            KEYS.join(", ")
        )));
    }
    let text_of = |key: &str| -> Result<Option<&str>, ConfigError> {
        entry
            .get(key)
            .map(|value| {
                value
                    .as_str()
                    .filter(|text| !text.trim().is_empty())
                    .ok_or_else(|| invalid(format!("[host.{name}] {key} isn't a string with text")))
            })
            .transpose()
    };
    let ssh =
        text_of("ssh")?.ok_or_else(|| invalid(format!("[host.{name}] has no ssh destination")))?;
    let role = match text_of("role")? {
        None | Some("bench") => Role::Bench,
        Some("build") => Role::Build,
        Some(other) => {
            return Err(invalid(format!(
                "[host.{name}] role {other:?} is neither bench nor build"
            )));
        }
    };
    let cpus = host::parse_cpus(text_of("cpus")?.unwrap_or("auto"))
        .map_err(|why| invalid(format!("[host.{name}] cpus: {why}")))?;
    Ok(HostConfig {
        name: name.to_owned(),
        ssh: ssh.to_owned(),
        role,
        workdir: text_of("workdir")?.unwrap_or(WORKDIR).to_owned(),
        cpus,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hosts_file_is_the_flag_then_xdg_then_home() {
        let (flag, xdg, home) = (
            Path::new("/etc/h.toml"),
            Path::new("/x"),
            Path::new("/home/u"),
        );
        for (given, want) in [
            ((Some(flag), Some(xdg), Some(home)), Some("/etc/h.toml")),
            (
                (None, Some(xdg), Some(home)),
                Some("/x/bench-harness/hosts.toml"),
            ),
            (
                (None, Some(Path::new("rel")), Some(home)),
                Some("/home/u/.config/bench-harness/hosts.toml"),
            ),
            (
                (None, None, Some(home)),
                Some("/home/u/.config/bench-harness/hosts.toml"),
            ),
            ((None, None, None), None),
        ] {
            assert_eq!(
                path(given.0, given.1, given.2),
                want.map(PathBuf::from),
                "{given:?}"
            );
        }
    }

    #[test]
    fn a_host_reads_its_table_and_refuses_a_wrong_one() {
        let full = "[host.quiet]\nssh = \"bench-quiet\"\nrole = \"bench\"\nworkdir = \"/w\"\n\
                    cpus = \"0,2\"\n[host.big]\nssh = \"u@big\"\nrole = \"build\"\n";
        assert_eq!(
            host(full, "f", "quiet"),
            Ok(HostConfig {
                name: "quiet".to_owned(),
                ssh: "bench-quiet".to_owned(),
                role: Role::Bench,
                workdir: "/w".to_owned(),
                cpus: CpuChoice::List(vec![0, 2]),
            })
        );
        assert_eq!(
            host(full, "f", "big").map(|host| (host.role, host.workdir, host.cpus)),
            Ok((Role::Build, WORKDIR.to_owned(), CpuChoice::Auto))
        );
        let refused = |text: &str, name: &str| host(text, "f", name).map_err(|why| why.to_string());
        for (text, name, why) in [
            (full, "gone", "f has no host gone, it has big, quiet"),
            ("", "gone", "f has no host gone, it has none"),
            (
                "[host.a]\nrole = \"bench\"\n",
                "a",
                "f: [host.a] has no ssh destination",
            ),
            (
                "[host.a]\nssh = \"a\"\nrol = \"bench\"\n",
                "a",
                "f: [host.a] has rol, and it takes ssh, role, workdir, cpus",
            ),
            (
                "[host.a]\nssh = \"a\"\nrole = \"quiet\"\n",
                "a",
                "f: [host.a] role \"quiet\" is neither bench nor build",
            ),
            (
                "[host.a]\nssh = \"\"\n",
                "a",
                "f: [host.a] ssh isn't a string with text",
            ),
            (
                "[hosts.a]\nssh = \"a\"\n",
                "a",
                "f: [hosts] isn't a table it reads, only [host.NAME]",
            ),
        ] {
            assert_eq!(refused(text, name), Err(why.to_owned()), "{text}");
        }
        assert!(
            refused("[host.a]\nssh = \"a\"\ncpus = \"0,0\"\n", "a")
                .is_err_and(|why| why.starts_with("f: [host.a] cpus: ")),
        );
    }
}
