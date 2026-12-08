//! State enums and their database spellings. Each list must match the `CHECK` constraint for its
//! column in `schema.rs`; the tests below insert every value to prove it.

use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown {kind} value {value:?}")]
pub struct ParseStateError {
    pub kind: &'static str,
    pub value: String,
}

macro_rules! db_enum {
    ($(#[$meta:meta])* $name:ident, $kind:literal { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name { $($variant),+ }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self { $($name::$variant => $text),+ }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = ParseStateError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($text => Ok($name::$variant),)+
                    _ => Err(ParseStateError { kind: $kind, value: s.to_string() }),
                }
            }
        }
    };
}

db_enum!(
    /// A run is `Active` until all its units settle (`Completed`) or `--fresh` replaces it
    /// (`Abandoned`). An interrupted run stays `Active`, which is what makes a rerun resume it.
    RunState, "run state" {
        Active => "active",
        Completed => "completed",
        Abandoned => "abandoned",
    }
);

db_enum!(
    /// plan.md §4, "Task lifecycle": the states of a unit (an archive or a media file).
    UnitState, "unit state" {
        Pending => "pending",
        Planning => "planning",
        Encoding => "encoding",
        Finalizing => "finalizing",
        Committing => "committing",
        Committed => "committed",
        Skipped => "skipped",
        Failed => "failed",
    }
);

impl UnitState {
    /// No more work will happen on a unit in this state during this run.
    pub fn is_settled(self) -> bool {
        matches!(
            self,
            UnitState::Committed | UnitState::Skipped | UnitState::Failed
        )
    }
}

db_enum!(
    /// Why a unit was skipped (E2.6).
    SkipReason, "skip reason" {
        Empty => "empty",
        NoWork => "no-work",
        NotSmaller => "not-smaller",
        Exists => "exists",
    }
);

db_enum!(
    /// plan.md §4, "Task lifecycle".
    TaskState, "task state" {
        Pending => "pending",
        Staged => "staged",
        Pushing => "pushing",
        Queued => "queued",
        Running => "running",
        Pulling => "pulling",
        Verifying => "verifying",
        Done => "done",
        Failed => "failed",
    }
);

impl TaskState {
    /// A task in one of these states holds a lease: exactly one open row in `attempts`.
    pub fn is_leased(self) -> bool {
        matches!(
            self,
            TaskState::Pushing
                | TaskState::Queued
                | TaskState::Running
                | TaskState::Pulling
                | TaskState::Verifying
        )
    }
}

db_enum!(
    /// How a task failure is retried (E3.3, E5.3).
    ErrorClass, "error class" {
        Transient => "transient",
        Deterministic => "deterministic",
        Capability => "capability",
    }
);

db_enum!(
    /// A cached classification of one input file (E2.1).
    Verdict, "classify verdict" {
        Todo => "todo",
        Done => "done",
        Empty => "empty",
    }
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Ledger;

    fn ledger() -> (tempfile::TempDir, Ledger) {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("xdis.db")).unwrap();
        (dir, ledger)
    }

    #[test]
    fn spellings_round_trip() {
        for s in RunState::ALL {
            assert_eq!(s.as_str().parse::<RunState>().unwrap(), *s);
        }
        for s in UnitState::ALL {
            assert_eq!(s.as_str().parse::<UnitState>().unwrap(), *s);
        }
        for s in TaskState::ALL {
            assert_eq!(s.as_str().parse::<TaskState>().unwrap(), *s);
        }
        for s in SkipReason::ALL {
            assert_eq!(s.as_str().parse::<SkipReason>().unwrap(), *s);
        }
        for s in ErrorClass::ALL {
            assert_eq!(s.as_str().parse::<ErrorClass>().unwrap(), *s);
        }
        for s in Verdict::ALL {
            assert_eq!(s.as_str().parse::<Verdict>().unwrap(), *s);
        }
        assert!("Running".parse::<TaskState>().is_err());
    }

    /// Every enum value passes its column's CHECK constraint, and a misspelling does not.
    #[test]
    fn check_constraints_match_enums() {
        let (_dir, ledger) = ledger();
        let c = ledger.conn();
        c.execute_batch(
            "INSERT INTO runs (id, identity, job, input, options_json, state, created_at, updated_at)
               VALUES ('r', 'i', 'j', x'2f', '{}', 'completed', 0, 0);
             INSERT INTO units (id, run_id, path, ordinal, size, mtime_ns, dev, ino, ctime_ns, updated_at)
               VALUES (1, 'r', x'2f61', 0, 0, 0, 0, 0, 0, 0);
             INSERT INTO tasks (id, unit_id, idx, spec_json, updated_at) VALUES (1, 1, 0, '{}', 0);",
        )
        .unwrap();
        let set = |sql: &str, value: &str| c.execute(sql, [value]);
        for s in RunState::ALL {
            // Only one active run per identity is allowed; this table has one row.
            set("UPDATE runs SET state = ?1", s.as_str()).unwrap();
        }
        for s in UnitState::ALL {
            set("UPDATE units SET state = ?1", s.as_str()).unwrap();
        }
        for s in SkipReason::ALL {
            set("UPDATE units SET skip_reason = ?1", s.as_str()).unwrap();
        }
        for s in TaskState::ALL {
            set("UPDATE tasks SET state = ?1", s.as_str()).unwrap();
        }
        for s in ErrorClass::ALL {
            set("UPDATE tasks SET error_class = ?1", s.as_str()).unwrap();
        }
        c.execute(
            "INSERT INTO classify_cache (job, path, size, mtime_ns, dev, ino, ctime_ns, verdict, checked_at)
             VALUES ('j', x'2f', 0, 0, 0, 0, 0, 'todo', 0)",
            [],
        )
        .unwrap();
        for s in Verdict::ALL {
            set("UPDATE classify_cache SET verdict = ?1", s.as_str()).unwrap();
        }
        assert!(set("UPDATE classify_cache SET verdict = ?1", "skipped").is_err());
        assert!(set("UPDATE runs SET state = ?1", "running").is_err());
        assert!(set("UPDATE units SET state = ?1", "done").is_err());
        assert!(set("UPDATE tasks SET state = ?1", "committed").is_err());
        assert!(set("UPDATE units SET skip_reason = ?1", "unknown").is_err());
        assert!(set("UPDATE tasks SET error_class = ?1", "fatal").is_err());
    }
}
