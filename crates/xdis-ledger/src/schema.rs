//! Schema migrations, tracked with `PRAGMA user_version`. Each migration runs in its own
//! transaction together with its version bump, so a crash mid-migration leaves the previous version.
//! Never edit a released migration: append a new one.

use rusqlite::{Connection, TransactionBehavior};

use crate::{Error, Result};

pub(crate) const MIGRATIONS: &[&str] = &[V1, V2, V3, V4];

/// Version 4: what `ffprobe` found in each video source (backlog-ffmpeg.md F1.1), and its scene
/// cuts (F2.2), shared by all runs and jobs. A row is valid only while the file's stat columns and
/// the row's own version still match, so a changed file or a newer probe shape is probed again.
/// `detector` names the scene settings that move cuts, so lists from different thresholds
/// coexist.
const V4: &str = r#"
CREATE TABLE probes (
    path       BLOB PRIMARY KEY,
    size       INTEGER NOT NULL,
    mtime_ns   INTEGER NOT NULL,
    dev        INTEGER NOT NULL,
    ino        INTEGER NOT NULL,
    ctime_ns   INTEGER NOT NULL,
    version    INTEGER NOT NULL,
    probe_json TEXT NOT NULL,
    probed_at  INTEGER NOT NULL
) STRICT;
CREATE TABLE scenes (
    path        BLOB NOT NULL,
    detector    TEXT NOT NULL,
    size        INTEGER NOT NULL,
    mtime_ns    INTEGER NOT NULL,
    dev         INTEGER NOT NULL,
    ino         INTEGER NOT NULL,
    ctime_ns    INTEGER NOT NULL,
    version     INTEGER NOT NULL,
    frames_json TEXT NOT NULL,
    detected_at INTEGER NOT NULL,
    PRIMARY KEY (path, detector)
) STRICT;
"#;

/// Version 3: archives a job could not convert, shared by all runs (plan.md step 10). A run skips
/// a file listed here while its size and mtime still match, so neither a resume nor a new run
/// encodes it again; `xxh3` (xxh3-128 of the whole file, in hex) identifies the content for processing it
/// later. Failed units already in the ledger are carried over, unhashed.
const V3: &str = r#"
CREATE TABLE failures (
    job        TEXT NOT NULL,
    path       BLOB NOT NULL,
    size       INTEGER NOT NULL,
    mtime_ns   INTEGER NOT NULL,
    xxh3       TEXT,
    error      TEXT NOT NULL,
    run_id     TEXT NOT NULL,
    failed_at  INTEGER NOT NULL,
    PRIMARY KEY (job, path)
) STRICT;
INSERT OR REPLACE INTO failures (job, path, size, mtime_ns, xxh3, error, run_id, failed_at)
    SELECT r.job, u.path, u.size, u.mtime_ns, NULL, COALESCE(u.error, 'failed'), u.run_id, u.updated_at
    FROM units u JOIN runs r ON r.id = u.run_id
    WHERE u.state = 'failed' AND COALESCE(u.error, '') != 'the source archive is gone'
    ORDER BY u.updated_at;
"#;

/// Version 2: what to do with an archive whose chunks have different calibration output (E8.6),
/// asked once per run.
const V2: &str = r#"
ALTER TABLE runs ADD COLUMN mixed_chunks TEXT CHECK (mixed_chunks IS NULL OR mixed_chunks IN ('keep', 'reencode'));
"#;

/// Version 1: every table named in plan.md E1.1.
///
/// Conventions:
/// - `*_at` columns are Unix milliseconds (UTC).
/// - Stat columns (`size`, `mtime_ns`, `dev`, `ino`, `ctime_ns`) are raw values. `u64` values are
///   stored bit-for-bit as SQLite's signed 64-bit integers.
/// - `STRICT` tables, and `CHECK` constraints for every state column whose values are listed in
///   `states.rs`.
const V1: &str = r#"
CREATE TABLE runs (
    id                   TEXT PRIMARY KEY,
    identity             TEXT NOT NULL,      -- xxh3-128 of the canonical run identity (E1.2)
    job                  TEXT NOT NULL,
    input                BLOB NOT NULL,      -- canonical input path, raw bytes
    output               BLOB,               -- canonical output root; NULL means in place
    options_json         TEXT NOT NULL,      -- canonical JSON of the identity options
    state                TEXT NOT NULL CHECK (state IN ('active', 'completed', 'abandoned')),
    baseline_fingerprint TEXT,               -- E8.2
    created_at           INTEGER NOT NULL,
    updated_at           INTEGER NOT NULL,
    completed_at         INTEGER
) STRICT;
-- At most one active run per identity: that is the run a rerun resumes.
CREATE UNIQUE INDEX runs_one_active ON runs (identity) WHERE state = 'active';
CREATE INDEX runs_by_identity ON runs (identity, created_at);

CREATE TABLE units (
    id           INTEGER PRIMARY KEY,
    run_id       TEXT NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    path         BLOB NOT NULL,
    ordinal      INTEGER NOT NULL,
    size         INTEGER NOT NULL,
    mtime_ns     INTEGER NOT NULL,
    dev          INTEGER NOT NULL,
    ino          INTEGER NOT NULL,
    ctime_ns     INTEGER NOT NULL,
    state        TEXT NOT NULL DEFAULT 'pending' CHECK (state IN (
                     'pending', 'planning', 'encoding', 'finalizing', 'committing',
                     'committed', 'skipped', 'failed')),
    skip_reason  TEXT CHECK (skip_reason IS NULL OR skip_reason IN ('empty', 'no-work', 'not-smaller', 'exists')),
    error        TEXT,
    bytes_before INTEGER,
    bytes_after  INTEGER,
    updated_at   INTEGER NOT NULL,
    UNIQUE (run_id, path)
) STRICT;
CREATE INDEX units_by_state ON units (run_id, state, ordinal);

CREATE TABLE tasks (
    id             INTEGER PRIMARY KEY,
    unit_id        INTEGER NOT NULL REFERENCES units (id) ON DELETE CASCADE,
    idx            INTEGER NOT NULL,
    spec_json      TEXT NOT NULL,
    state          TEXT NOT NULL DEFAULT 'pending' CHECK (state IN (
                       'pending', 'staged', 'pushing', 'queued', 'running', 'pulling', 'verifying',
                       'done', 'failed')),
    epoch          INTEGER NOT NULL DEFAULT 0,   -- leases granted so far = rows in attempts
    failures       INTEGER NOT NULL DEFAULT 0,   -- failures the retry policy counts (E5.3)
    worker         TEXT,
    session_id     TEXT,
    fingerprint_id TEXT,                         -- the fingerprint that produced the output (E8.6)
    error_class    TEXT CHECK (error_class IS NULL OR error_class IN ('transient', 'deterministic', 'capability')),
    last_error     TEXT,
    manifest_json  TEXT,
    updated_at     INTEGER NOT NULL,
    UNIQUE (unit_id, idx)
) STRICT;
CREATE INDEX tasks_by_state ON tasks (unit_id, state);

CREATE TABLE attempts (
    task_id     INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
    epoch       INTEGER NOT NULL,
    worker      TEXT NOT NULL,
    session_id  TEXT,
    started_at  INTEGER NOT NULL,
    ended_at    INTEGER,
    outcome     TEXT CHECK (outcome IS NULL OR outcome IN ('done', 'failed', 'requeued')),
    error_class TEXT CHECK (error_class IS NULL OR error_class IN ('transient', 'deterministic', 'capability')),
    counted     INTEGER NOT NULL DEFAULT 0 CHECK (counted IN (0, 1)),
    error       TEXT,
    PRIMARY KEY (task_id, epoch)
) STRICT;

CREATE TABLE sessions (
    id               TEXT PRIMARY KEY,
    run_id           TEXT NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    worker           TEXT NOT NULL,
    fingerprint_id   TEXT,
    fingerprint_json TEXT,
    started_at       INTEGER NOT NULL,
    ended_at         INTEGER,
    end_reason       TEXT
) STRICT;

CREATE TABLE approvals (
    run_id         TEXT NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    fingerprint_id TEXT NOT NULL,
    worker         TEXT NOT NULL,
    decision       TEXT NOT NULL CHECK (decision IN ('accept', 'exclude', 'baseline')),
    decided_at     INTEGER NOT NULL,
    PRIMARY KEY (run_id, fingerprint_id)
) STRICT;

CREATE TABLE commit_intents (
    unit_id      INTEGER PRIMARY KEY REFERENCES units (id) ON DELETE CASCADE,
    part_path    BLOB NOT NULL,
    part_size    INTEGER NOT NULL,
    part_xxh3    TEXT NOT NULL,
    src_size     INTEGER NOT NULL,
    src_mtime_ns INTEGER NOT NULL,
    src_dev      INTEGER NOT NULL,
    src_ino      INTEGER NOT NULL,
    src_ctime_ns INTEGER NOT NULL,
    dst_path     BLOB NOT NULL,
    created_at   INTEGER NOT NULL
) STRICT;

-- Shared by all runs of a job, so a resumed or fresh scan of an unchanged tree reopens no archive
-- (E2.1). A row is valid only while the file's stat columns still match.
CREATE TABLE classify_cache (
    job        TEXT NOT NULL,
    path       BLOB NOT NULL,
    size       INTEGER NOT NULL,
    mtime_ns   INTEGER NOT NULL,
    dev        INTEGER NOT NULL,
    ino        INTEGER NOT NULL,
    ctime_ns   INTEGER NOT NULL,
    verdict    TEXT NOT NULL CHECK (verdict IN ('todo', 'done', 'empty')),
    detail     TEXT,
    checked_at INTEGER NOT NULL,
    PRIMARY KEY (job, path)
) STRICT;
"#;

pub(crate) fn version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

pub(crate) fn migrate(conn: &mut Connection) -> Result<()> {
    let supported = MIGRATIONS.len() as i64;
    loop {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Exclusive)?;
        // Read the version inside the lock, so two processes never apply the same migration.
        let found = version(&tx)?;
        if found > supported {
            return Err(Error::SchemaTooNew { found, supported });
        }
        if found == supported {
            return Ok(());
        }
        tx.execute_batch(MIGRATIONS[found as usize])?;
        tx.execute_batch(&format!("PRAGMA user_version = {}", found + 1))?;
        tx.commit()?;
    }
}
