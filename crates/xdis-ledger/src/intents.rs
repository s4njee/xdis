//! Commit intents (plan.md E6): written before a part is renamed over its destination, deleted in
//! the same transaction that marks the unit committed. An intent found on start means a commit was
//! cut short, and says enough to finish or undo it (E6.3).

use std::path::PathBuf;

use rusqlite::params;

use crate::runs::{path_blob, path_from_blob};
use crate::time::now_ms;
use crate::{FileStamp, Ledger, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitIntent {
    pub unit_id: i64,
    pub part: PathBuf,
    pub part_size: u64,
    /// xxh3-128 of the part, 32 lowercase hex digits.
    pub part_xxh3: String,
    /// The source as it was when the part was made.
    pub src_stamp: FileStamp,
    /// Where the part goes: the source itself in place, or the output path.
    pub dst: PathBuf,
}

impl Ledger {
    /// Records the intent and moves the unit to `committing`, in one transaction (E6.1 step 2).
    pub fn record_intent(&mut self, intent: &CommitIntent) -> Result<()> {
        self.write(|tx| {
            let now = now_ms();
            let [size, mtime, dev, ino, ctime] = intent.src_stamp.to_sql();
            tx.execute(
                "INSERT INTO commit_intents (unit_id, part_path, part_size, part_xxh3, src_size, src_mtime_ns,
                   src_dev, src_ino, src_ctime_ns, dst_path, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT (unit_id) DO UPDATE SET part_path = excluded.part_path, part_size = excluded.part_size,
                   part_xxh3 = excluded.part_xxh3, src_size = excluded.src_size, src_mtime_ns = excluded.src_mtime_ns,
                   src_dev = excluded.src_dev, src_ino = excluded.src_ino, src_ctime_ns = excluded.src_ctime_ns,
                   dst_path = excluded.dst_path, created_at = excluded.created_at",
                params![
                    intent.unit_id,
                    path_blob(&intent.part),
                    intent.part_size as i64,
                    intent.part_xxh3,
                    size,
                    mtime,
                    dev,
                    ino,
                    ctime,
                    path_blob(&intent.dst),
                    now
                ],
            )?;
            tx.execute(
                "UPDATE units SET state = 'committing', updated_at = ?1 WHERE id = ?2",
                params![now, intent.unit_id],
            )?;
            Ok(())
        })
    }

    /// The intents left in a run, by unit.
    pub fn intents(&self, run_id: &str) -> Result<Vec<CommitIntent>> {
        let mut stmt = self.conn().prepare(
            "SELECT c.unit_id, c.part_path, c.part_size, c.part_xxh3, c.src_size, c.src_mtime_ns, c.src_dev,
                    c.src_ino, c.src_ctime_ns, c.dst_path
             FROM commit_intents c JOIN units u ON u.id = c.unit_id WHERE u.run_id = ?1 ORDER BY c.unit_id",
        )?;
        let rows = stmt.query_map([run_id], |r| {
            Ok(CommitIntent {
                unit_id: r.get(0)?,
                part: path_from_blob(r.get(1)?),
                part_size: r.get::<_, i64>(2)? as u64,
                part_xxh3: r.get(3)?,
                src_stamp: FileStamp::from_sql([r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?]),
                dst: path_from_blob(r.get(9)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Forgets an intent whose commit will be redone from scratch.
    pub fn drop_intent(&mut self, unit_id: i64) -> Result<()> {
        self.write(|tx| {
            tx.execute("DELETE FROM commit_intents WHERE unit_id = ?1", [unit_id])?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NewUnit, RunSpec, UnitEnd, UnitState};

    #[test]
    fn intents_are_recorded_listed_and_cleared_by_settling() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = Ledger::open(&dir.path().join("xdis.db")).unwrap();
        let spec = RunSpec {
            job: "j".into(),
            input: "/in".into(),
            output: None,
            options: serde_json::json!({}),
        };
        let run = ledger.open_run(&spec, false).unwrap().run.id;
        let stamp = FileStamp {
            size: 10,
            mtime_ns: 1,
            dev: 2,
            ino: 3,
            ctime_ns: 4,
        };
        let units = ledger
            .add_units(
                &run,
                &[
                    NewUnit {
                        path: "/in/a.cbz".into(),
                        ordinal: 0,
                        stamp,
                    },
                    NewUnit {
                        path: "/in/b.cbz".into(),
                        ordinal: 1,
                        stamp,
                    },
                ],
            )
            .unwrap();
        let intent = |unit_id| CommitIntent {
            unit_id,
            part: "/in/.xdis-part".into(),
            part_size: 7,
            part_xxh3: "ab".repeat(16),
            src_stamp: stamp,
            dst: "/in/a.cbz".into(),
        };
        ledger.record_intent(&intent(units[0])).unwrap();
        ledger.record_intent(&intent(units[1])).unwrap();
        assert_eq!(ledger.unit(units[0]).unwrap().state, UnitState::Committing);
        assert_eq!(
            ledger.intents(&run).unwrap(),
            [intent(units[0]), intent(units[1])]
        );
        ledger
            .settle_unit(
                units[0],
                &UnitEnd::Committed {
                    bytes_before: 10,
                    bytes_after: 7,
                },
            )
            .unwrap();
        ledger.drop_intent(units[1]).unwrap();
        assert!(ledger.intents(&run).unwrap().is_empty());
    }
}
