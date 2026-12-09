//! xdis: distributed, fault-tolerant batch runs. See `plan.md` at the repository root.

pub mod cli;
pub mod comics;
pub mod config;
pub mod cpus;
pub mod display;
pub mod doctor;
pub mod fingerprint;
pub mod guard;
pub mod host;
pub mod job;
pub mod keys;
pub mod media;
pub mod paths;
pub mod remote;
pub mod session;
pub mod tui;
pub mod view;
pub mod worker;
pub mod xd;

/// Reads each `XDO_*` environment variable, from before the project was called xdis, as its
/// `XDIS_*` name, unless that is set too. Runs first in `main`, before any thread starts, and
/// the workers and commands started later inherit the result.
pub fn legacy_env() {
    for (key, value) in std::env::vars_os() {
        let Some(rest) = key.to_str().and_then(|k| k.strip_prefix("XDO_")) else {
            continue;
        };
        let new = format!("XDIS_{rest}");
        if std::env::var_os(&new).is_none() {
            std::env::set_var(new, value);
        }
    }
}
