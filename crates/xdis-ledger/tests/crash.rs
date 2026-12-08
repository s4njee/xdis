//! plan.md E1.1: kill a process with SIGKILL while it makes random ledger transitions, reopen the
//! ledger, and check that it is consistent. Repeated many times against the same database.
//!
//! The test re-runs its own binary as the child: with `XDIS_CRASH_CHILD_DB` set, the test function
//! becomes the child's loop instead.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use xdis_ledger::{AttemptEnd, ErrorClass, FileStamp, Ledger, NewTask, NewUnit, RunSpec, TaskState};

const CHILD_ENV: &str = "XDIS_CRASH_CHILD_DB";
const TASKS: u32 = 16;

/// xorshift64*, seeded from the clock and pid: no `rand` dependency needed.
struct Rng(u64);

impl Rng {
    fn new() -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64;
        Self((nanos ^ u64::from(std::process::id()).rotate_left(32)) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn spec() -> RunSpec {
    RunSpec {
        job: "crash-test".into(),
        input: "/in".into(),
        output: None,
        options: serde_json::json!({}),
    }
}

/// Loops until killed (or 60 s pass), making random lease transitions.
fn child(db: &Path) -> ! {
    let mut ledger = Ledger::open(db).unwrap();
    let run = ledger.open_run(&spec(), false).unwrap().run;
    let stamp = FileStamp {
        size: 1,
        mtime_ns: 1,
        dev: 1,
        ino: 1,
        ctime_ns: 1,
    };
    let unit = ledger
        .add_units(
            &run.id,
            &[NewUnit {
                path: "/in/a.cbz".into(),
                ordinal: 0,
                stamp,
            }],
        )
        .unwrap()[0];
    let existing: Vec<i64> = {
        // Tasks are created once; later children reuse them. add_tasks is one transaction, so
        // either all of them exist or none do.
        let found = (0..TASKS)
            .filter_map(|i| task_id(&ledger, unit, i))
            .collect::<Vec<_>>();
        if found.is_empty() {
            let new: Vec<NewTask> = (0..TASKS)
                .map(|idx| NewTask {
                    idx,
                    spec_json: "{}".into(),
                })
                .collect();
            ledger.add_tasks(unit, &new).unwrap()
        } else {
            assert_eq!(found.len(), TASKS as usize, "add_tasks was not atomic");
            found
        }
    };
    let mut rng = Rng::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        let task = existing[rng.below(existing.len() as u64) as usize];
        match ledger.task_state(task).unwrap() {
            TaskState::Done | TaskState::Failed => {
                // Put finished tasks back into play by hand, so the loop never runs dry.
                reset(&ledger, task);
            }
            TaskState::Staged | TaskState::Pending => {
                let first = if rng.below(2) == 0 {
                    TaskState::Pushing
                } else {
                    TaskState::Running
                };
                ledger.begin_attempt(task, "w", Some("s"), first).unwrap();
            }
            _ => {
                let epoch = current_epoch(&ledger, task);
                let lease = xdis_ledger::Lease { task_id: task, epoch };
                let end = match rng.below(4) {
                    0 => AttemptEnd::Done {
                        manifest_json: Some("{}".into()),
                        fingerprint_id: None,
                    },
                    1 => AttemptEnd::Requeued {
                        reason: "lost".into(),
                    },
                    2 => AttemptEnd::Failed {
                        class: ErrorClass::Transient,
                        error: "x".into(),
                        counted: true,
                        give_up: rng.below(3) == 0,
                    },
                    _ => {
                        ledger.advance(lease, TaskState::Verifying).unwrap();
                        continue;
                    }
                };
                ledger.end_attempt(lease, &end).unwrap();
            }
        }
    }
    std::process::exit(0)
}

fn task_id(ledger: &Ledger, unit: i64, idx: u32) -> Option<i64> {
    // The public API has no lookup by index yet, so open a second, read-only connection.
    let conn = rusqlite_conn(ledger.path());
    conn.query_row(
        "SELECT id FROM tasks WHERE unit_id = ?1 AND idx = ?2",
        (unit, idx),
        |r| r.get(0),
    )
    .ok()
}

fn current_epoch(ledger: &Ledger, task: i64) -> i64 {
    rusqlite_conn(ledger.path())
        .query_row("SELECT epoch FROM tasks WHERE id = ?1", [task], |r| r.get(0))
        .unwrap()
}

/// Returns a finished task to `staged`, keeping its attempt history (and so the invariants).
fn reset(ledger: &Ledger, task: i64) {
    rusqlite_conn(ledger.path())
        .execute("UPDATE tasks SET state = 'staged' WHERE id = ?1", [task])
        .unwrap();
}

fn rusqlite_conn(path: &Path) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.busy_timeout(Duration::from_secs(10)).unwrap();
    conn
}

#[test]
fn sigkill_during_transitions_leaves_a_consistent_ledger() {
    if let Some(db) = std::env::var_os(CHILD_ENV) {
        child(Path::new(&db));
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("xdis.db");
    let exe = std::env::current_exe().unwrap();
    let mut rng = Rng::new();
    let mut transitions_seen: i64 = 0;
    for round in 0..25 {
        let mut child = Command::new(&exe)
            .args([
                "sigkill_during_transitions_leaves_a_consistent_ledger",
                "--exact",
                "--nocapture",
            ])
            .env(CHILD_ENV, &db)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(40 + rng.below(160)));
        child.kill().unwrap(); // SIGKILL on Unix
        child.wait().unwrap();

        let ledger = Ledger::open(&db).unwrap_or_else(|e| panic!("round {round}: reopen failed: {e}"));
        let integrity = ledger.check_integrity().unwrap();
        assert!(integrity.is_empty(), "round {round}: {integrity:?}");
        let invariants = ledger.check_lease_invariants().unwrap();
        assert!(invariants.is_empty(), "round {round}: {invariants:?}");
        transitions_seen = rusqlite_conn(&db)
            .query_row("SELECT count(*) FROM attempts", [], |r| r.get(0))
            .unwrap();
    }
    assert!(
        transitions_seen > 100,
        "the children made too few transitions ({transitions_seen}) to prove much"
    );
}
