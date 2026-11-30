use std::{
    collections::BTreeMap,
    fmt::Display,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OptionalExtension, Row, params, types::Type};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    archive::FileIdentity,
    media::Video,
    scan::{Overlap, ScanResult},
};

// Bump the relevant version when the fingerprint format or comparison behavior changes.
const ANALYSIS_VERSION: i64 = 1;
const COMPARISON_VERSION: i64 = 1;
const SCHEMA_VERSION: i64 = 1;
const WEEK_SECONDS: u64 = 7 * 24 * 60 * 60;
const MIN_RECLAIM_BYTES: u64 = 64 * 1024 * 1024;

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS searches (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        status TEXT NOT NULL CHECK (status IN ('pending', 'completed', 'cancelled')),
        folders TEXT NOT NULL,
        minimum REAL NOT NULL CHECK (minimum > 0),
        mounts TEXT,
        nested_mounts TEXT NOT NULL DEFAULT '{}',
        comparison_version INTEGER NOT NULL,
        stage TEXT NOT NULL DEFAULT 'walking',
        done INTEGER NOT NULL DEFAULT 0,
        total INTEGER NOT NULL DEFAULT 0,
        completed_at INTEGER
    );
    CREATE UNIQUE INDEX IF NOT EXISTS one_pending_search ON searches (status)
        WHERE status = 'pending';
    CREATE UNIQUE INDEX IF NOT EXISTS one_completed_search ON searches (status)
        WHERE status = 'completed';

    CREATE TABLE IF NOT EXISTS analyses (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        path TEXT NOT NULL,
        identity TEXT NOT NULL,
        version INTEGER NOT NULL,
        attempt INTEGER NOT NULL,
        video TEXT NOT NULL,
        digest BLOB NOT NULL,
        frames BLOB NOT NULL,
        warning TEXT,
        last_used INTEGER NOT NULL DEFAULT (unixepoch()),
        CHECK ((attempt = 0 AND warning IS NULL) OR (attempt > 0 AND warning IS NOT NULL)),
        UNIQUE (path, identity, version, attempt)
    );
    CREATE INDEX IF NOT EXISTS analyses_by_content ON analyses (version, digest)
        WHERE warning IS NULL;
    CREATE TABLE IF NOT EXISTS comparisons (
        id INTEGER PRIMARY KEY,
        a INTEGER NOT NULL REFERENCES analyses (id) ON DELETE CASCADE,
        b INTEGER NOT NULL REFERENCES analyses (id) ON DELETE CASCADE,
        minimum REAL NOT NULL,
        version INTEGER NOT NULL,
        overlaps TEXT,
        last_used INTEGER NOT NULL DEFAULT (unixepoch()),
        UNIQUE (a, b, minimum, version)
    );
    CREATE INDEX IF NOT EXISTS comparisons_by_b ON comparisons (b);
    CREATE TABLE IF NOT EXISTS search_analyses (
        search_id INTEGER NOT NULL REFERENCES searches (id) ON DELETE CASCADE,
        analysis_id INTEGER NOT NULL REFERENCES analyses (id),
        PRIMARY KEY (search_id, analysis_id)
    );
    CREATE INDEX IF NOT EXISTS analyses_by_search_reference ON search_analyses (analysis_id);
    CREATE TABLE IF NOT EXISTS search_comparisons (
        id INTEGER PRIMARY KEY,
        search_id INTEGER NOT NULL REFERENCES searches (id) ON DELETE CASCADE,
        comparison_id INTEGER NOT NULL REFERENCES comparisons (id),
        has_matches INTEGER NOT NULL,
        UNIQUE (search_id, comparison_id)
    );
    CREATE INDEX IF NOT EXISTS comparisons_by_search_reference ON search_comparisons (comparison_id);
    CREATE INDEX IF NOT EXISTS search_discovery_order ON search_comparisons (search_id, id)
        WHERE has_matches = 1;
    CREATE TABLE IF NOT EXISTS search_warnings (
        id INTEGER PRIMARY KEY,
        search_id INTEGER NOT NULL REFERENCES searches (id) ON DELETE CASCADE,
        warning TEXT NOT NULL,
        UNIQUE (search_id, warning)
    );
    CREATE TABLE IF NOT EXISTS maintenance (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        last_run INTEGER NOT NULL
    );
";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Stage {
    Walking,
    Analyzing,
    Comparing,
}

impl Stage {
    fn db_value(self) -> &'static str {
        match self {
            Self::Walking => "walking",
            Self::Analyzing => "analyzing",
            Self::Comparing => "comparing",
        }
    }
}

#[derive(Clone)]
pub(crate) struct Run {
    pub(crate) id: i64,
    pub(crate) folders: Vec<PathBuf>,
    pub(crate) minimum: f64,
    pub(crate) mounts: Option<Vec<Option<String>>>,
    pub(crate) nested_mounts: BTreeMap<PathBuf, String>,
    pub(crate) stage: Stage,
    pub(crate) done: usize,
    pub(crate) total: usize,
    pub(crate) completed_at: Option<u64>,
}

pub(crate) struct Analysis {
    pub(crate) video: Video,
    pub(crate) digest: Vec<u8>,
}

pub(crate) struct PairWrite {
    pub(crate) a: usize,
    pub(crate) b: usize,
    pub(crate) overlaps: Vec<Overlap>,
}

pub(crate) struct Store {
    db: Connection,
}

fn storage_error(error: impl Display) -> String {
    format!("検索データを保存または読み込みできません。{error}")
}

fn json<T: Serialize + ?Sized>(value: &T) -> Result<String, String> {
    serde_json::to_string(value).map_err(storage_error)
}

fn decode<T: DeserializeOwned>(row: &Row<'_>, index: usize) -> rusqlite::Result<T> {
    serde_json::from_str(row.get_ref(index)?.as_str()?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
    })
}

fn integer<T: TryFrom<i64>>(row: &Row<'_>, index: usize) -> rusqlite::Result<T> {
    let value = row.get(index)?;
    T::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

fn bind_integer(value: impl TryInto<i64>) -> Result<i64, String> {
    value
        .try_into()
        .map_err(|_| "検索データの数値が SQLite の範囲を超えています。".into())
}

fn run_from_row(row: &Row<'_>) -> rusqlite::Result<Run> {
    let stage = match row.get_ref(4)?.as_str()? {
        "walking" => Stage::Walking,
        "analyzing" => Stage::Analyzing,
        "comparing" => Stage::Comparing,
        value => return Err(rusqlite::Error::InvalidParameterName(value.into())),
    };
    Ok(Run {
        id: row.get(0)?,
        folders: decode(row, 1)?,
        minimum: row.get(2)?,
        mounts: if row.get_ref(3)?.data_type() == Type::Null {
            None
        } else {
            decode(row, 3)?
        },
        stage,
        done: integer(row, 5)?,
        total: integer(row, 6)?,
        completed_at: if row.get_ref(7)?.data_type() == Type::Null {
            None
        } else {
            Some(integer(row, 7)?)
        },
        nested_mounts: decode(row, 8)?,
    })
}

fn video_from_row(row: &Row<'_>) -> rusqlite::Result<Video> {
    let mut video: Video = decode(row, 1)?;
    video.id = integer(row, 0)?;
    Ok(video)
}

fn analysis_from_row(row: &Row<'_>) -> rusqlite::Result<Analysis> {
    Ok(Analysis {
        video: video_from_row(row)?,
        digest: row.get(2)?,
    })
}

fn overlaps_from_row(row: &Row<'_>) -> rusqlite::Result<Vec<Overlap>> {
    if row.get_ref(0)?.data_type() == Type::Null {
        Ok(Vec::new())
    } else {
        decode(row, 0)
    }
}

fn require_pending_change(count: usize) -> Result<(), String> {
    if count != 1 {
        return Err("再開可能な検索が見つかりません。".into());
    }
    Ok(())
}

impl Store {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(storage_error)?;
        }
        let mut db = Connection::open(path).map_err(storage_error)?;
        db.busy_timeout(Duration::from_secs(5))
            .map_err(storage_error)?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;",
        )
        .map_err(storage_error)?;
        let version = db
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .map_err(storage_error)?;
        match version {
            0 => {
                let transaction = db.transaction().map_err(storage_error)?;
                transaction.execute_batch(SCHEMA).map_err(storage_error)?;
                transaction
                    .pragma_update(None, "user_version", SCHEMA_VERSION)
                    .map_err(storage_error)?;
                transaction.commit().map_err(storage_error)?;
            }
            SCHEMA_VERSION => {}
            _ => return Err("検索データには対応するバージョンのアプリが必要です。".into()),
        }
        Ok(Self { db })
    }

    fn selected_run(&self, status: &str) -> Result<Option<Run>, String> {
        self.db
            .query_row(
                "SELECT id, folders, minimum, mounts, stage, done, total, completed_at, nested_mounts
                 FROM searches WHERE status = ?1",
                [status],
                run_from_row,
            )
            .optional()
            .map_err(storage_error)
    }

    pub(crate) fn pending(&self) -> Result<Option<Run>, String> {
        self.selected_run("pending")
    }

    pub(crate) fn completed(&self) -> Result<Option<Run>, String> {
        self.selected_run("completed")
    }

    pub(crate) fn start(
        &self,
        folders: &[PathBuf],
        minimum: f64,
        mounts: Option<Vec<Option<String>>>,
        nested_mounts: BTreeMap<PathBuf, String>,
    ) -> Result<Run, String> {
        let id = self
            .db
            .query_row(
                "INSERT INTO searches (status, folders, minimum, comparison_version, mounts, nested_mounts)
                 VALUES ('pending', ?1, ?2, ?3, ?4, ?5)
                 RETURNING id",
                params![
                    json(folders)?,
                    minimum,
                    COMPARISON_VERSION,
                    mounts.as_ref().map(json).transpose()?,
                    json(&nested_mounts)?
                ],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        Ok(Run {
            id,
            folders: folders.to_vec(),
            minimum,
            mounts,
            nested_mounts,
            stage: Stage::Walking,
            done: 0,
            total: 0,
            completed_at: None,
        })
    }

    pub(crate) fn set_progress(&self, run: &Run) -> Result<(), String> {
        persist_progress(&self.db, run)
    }

    pub(crate) fn complete(&self, run: &Run, now: u64) -> Result<(), String> {
        let transaction = self.db.unchecked_transaction().map_err(storage_error)?;
        transaction
            .execute("DELETE FROM searches WHERE status = 'completed'", [])
            .map_err(storage_error)?;
        require_pending_change(
            transaction
                .execute(
                    "UPDATE searches SET status = 'completed', stage = 'comparing',
                     done = ?2, total = ?2, completed_at = ?3 WHERE id = ?1 AND status = 'pending'",
                    params![run.id, bind_integer(run.total)?, bind_integer(now)?],
                )
                .map_err(storage_error)?,
        )?;
        transaction.commit().map_err(storage_error)
    }

    pub(crate) fn cancel(&self, run: &Run) -> Result<(), String> {
        require_pending_change(
            self.db
                .execute(
                    "UPDATE searches SET status = 'cancelled' WHERE id = ?1 AND status = 'pending'",
                    [run.id],
                )
                .map_err(storage_error)?,
        )
    }

    pub(crate) fn result(&self, run: &Run) -> Result<ScanResult, String> {
        // Read a consistent snapshot even if the worker commits its next unit from another connection.
        let transaction = self.db.unchecked_transaction().map_err(storage_error)?;
        let (videos, mut warnings) = {
            let mut statement = transaction
                .prepare_cached(
                    "SELECT a.id, a.video, a.warning FROM search_analyses AS link
                     JOIN analyses AS a ON a.id = link.analysis_id
                     WHERE link.search_id = ?1 ORDER BY a.path",
                )
                .map_err(storage_error)?;
            let mut rows = statement.query([run.id]).map_err(storage_error)?;
            let mut videos = Vec::new();
            let mut warnings = Vec::new();
            while let Some(row) = rows.next().map_err(storage_error)? {
                videos.push(video_from_row(row).map_err(storage_error)?);
                warnings.extend(row.get::<_, Option<String>>(2).map_err(storage_error)?);
            }
            (videos, warnings)
        };
        let mut warning_statement = transaction
            .prepare_cached("SELECT warning FROM search_warnings WHERE search_id = ?1 ORDER BY id")
            .map_err(storage_error)?;
        let run_warnings = warning_statement
            .query_map([run.id], |row| row.get(0))
            .map_err(storage_error)?;
        for warning in run_warnings {
            warnings.push(warning.map_err(storage_error)?);
        }
        let mut match_statement = transaction
            .prepare_cached(
                "SELECT c.overlaps FROM search_comparisons AS link
                 JOIN comparisons AS c ON c.id = link.comparison_id
                 WHERE link.search_id = ?1 AND link.has_matches = 1 ORDER BY link.id",
            )
            .map_err(storage_error)?;
        let rows = match_statement
            .query_map([run.id], |row| decode::<Vec<Overlap>>(row, 0))
            .map_err(storage_error)?;
        let mut matches = Vec::new();
        for overlaps in rows {
            matches.extend(overlaps.map_err(storage_error)?);
        }
        Ok(ScanResult {
            videos,
            matches,
            warnings,
        })
    }

    pub(crate) fn reconcile(
        &self,
        run: &Run,
        inventory: &BTreeMap<PathBuf, FileIdentity>,
        warnings: &[String],
    ) -> Result<(), String> {
        let transaction = self.db.unchecked_transaction().map_err(storage_error)?;
        let removed = {
            let mut statement = transaction
                .prepare(
                    "SELECT a.id, a.path, a.identity, a.version FROM search_analyses AS link
                     JOIN analyses AS a ON a.id = link.analysis_id WHERE link.search_id = ?1",
                )
                .map_err(storage_error)?;
            let mut rows = statement.query([run.id]).map_err(storage_error)?;
            let mut removed = Vec::new();
            while let Some(row) = rows.next().map_err(storage_error)? {
                let path = Path::new(
                    row.get_ref(1)
                        .map_err(storage_error)?
                        .as_str()
                        .map_err(storage_error)?,
                );
                let identity: FileIdentity = decode(row, 2).map_err(storage_error)?;
                if inventory.get(path) != Some(&identity)
                    || row.get::<_, i64>(3).map_err(storage_error)? != ANALYSIS_VERSION
                {
                    removed.push(row.get::<_, i64>(0).map_err(storage_error)?);
                }
            }
            removed
        };
        {
            let mut unlink_pairs = transaction
                .prepare(
                    "DELETE FROM search_comparisons
                     WHERE search_id = ?1 AND comparison_id IN (
                         SELECT id FROM comparisons WHERE a = ?2 OR b = ?2
                     )",
                )
                .map_err(storage_error)?;
            let mut unlink_analysis = transaction
                .prepare("DELETE FROM search_analyses WHERE search_id = ?1 AND analysis_id = ?2")
                .map_err(storage_error)?;
            for id in removed {
                unlink_pairs
                    .execute(params![run.id, id])
                    .map_err(storage_error)?;
                unlink_analysis
                    .execute(params![run.id, id])
                    .map_err(storage_error)?;
            }
        }
        let upgraded = transaction
            .execute(
                "UPDATE searches SET comparison_version = ?2
                 WHERE id = ?1 AND comparison_version <> ?2",
                params![run.id, COMPARISON_VERSION],
            )
            .map_err(storage_error)?;
        if upgraded != 0 {
            transaction
                .execute(
                    "DELETE FROM search_comparisons WHERE search_id = ?1",
                    [run.id],
                )
                .map_err(storage_error)?;
        }
        transaction
            .execute("DELETE FROM search_warnings WHERE search_id = ?1", [run.id])
            .map_err(storage_error)?;
        for warning in warnings {
            insert_warning(&transaction, run.id, warning)?;
        }
        persist_progress(&transaction, run)?;
        transaction.commit().map_err(storage_error)
    }

    pub(crate) fn find_analysis(
        &self,
        run: &Run,
        path: &Path,
        identity: &FileIdentity,
    ) -> Result<Option<Analysis>, String> {
        self.db
            .prepare_cached(
                "SELECT id, video, digest FROM analyses
                 WHERE path = ?1 AND identity = ?2 AND version = ?3 AND attempt IN (0, ?4)
                 ORDER BY attempt DESC LIMIT 1",
            )
            .map_err(storage_error)?
            .query_row(
                params![path_text(path)?, json(identity)?, ANALYSIS_VERSION, run.id],
                analysis_from_row,
            )
            .optional()
            .map_err(storage_error)
    }

    pub(crate) fn save_analysis(
        &self,
        run: &Run,
        video: &Video,
        digest: &[u8],
        frames: &[u8],
        warning: Option<&str>,
    ) -> Result<Analysis, String> {
        // Keep a decode warning and its dependent comparisons within the search that found it.
        let attempt = warning.map_or(0, |_| run.id);
        let transaction = self.db.unchecked_transaction().map_err(storage_error)?;
        let analysis = transaction
            .prepare_cached(
                "INSERT INTO analyses (path, identity, version, attempt, video, digest, frames, warning)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (path, identity, version, attempt) DO UPDATE SET attempt = excluded.attempt
                 RETURNING id, video, digest",
            )
            .map_err(storage_error)?
            .query_row(
                params![
                    path_text(&video.path)?,
                    json(&video.identity)?,
                    ANALYSIS_VERSION,
                    attempt,
                    json(video)?,
                    digest,
                    frames,
                    warning
                ],
                analysis_from_row,
            )
            .map_err(storage_error)?;
        transaction.commit().map_err(storage_error)?;
        Ok(analysis)
    }

    pub(crate) fn find_content(&self, digest: &[u8]) -> Result<Option<Analysis>, String> {
        self.db
            .prepare_cached(
                "SELECT id, video, digest FROM analyses WHERE version = ?1 AND digest = ?2
                 AND warning IS NULL LIMIT 1",
            )
            .map_err(storage_error)?
            .query_row(params![ANALYSIS_VERSION, digest], analysis_from_row)
            .optional()
            .map_err(storage_error)
    }

    pub(crate) fn frames(&self, id: usize) -> Result<Vec<u8>, String> {
        self.db
            .prepare_cached("SELECT frames FROM analyses WHERE id = ?1")
            .map_err(storage_error)?
            .query_row([bind_integer(id)?], |row| row.get(0))
            .map_err(storage_error)
    }

    pub(crate) fn link_analysis(&self, run: &Run, id: usize) -> Result<(), String> {
        let id = bind_integer(id)?;
        let transaction = self.db.unchecked_transaction().map_err(storage_error)?;
        let linked = transaction
            .prepare_cached(
                "INSERT INTO search_analyses (search_id, analysis_id) VALUES (?1, ?2)
                 ON CONFLICT DO NOTHING",
            )
            .map_err(storage_error)?
            .execute(params![run.id, id])
            .map_err(storage_error)?;
        if linked != 0 {
            transaction
                .prepare_cached("UPDATE analyses SET last_used = unixepoch() WHERE id = ?1")
                .map_err(storage_error)?
                .execute([id])
                .map_err(storage_error)?;
        }
        transaction.commit().map_err(storage_error)
    }

    pub(crate) fn warn(&self, run: &Run, warning: &str) -> Result<(), String> {
        insert_warning(&self.db, run.id, warning)
    }

    pub(crate) fn pair_count(&self, run: &Run) -> Result<usize, String> {
        self.db
            .query_row(
                "SELECT COUNT(*) FROM search_comparisons WHERE search_id = ?1",
                [run.id],
                |row| integer(row, 0),
            )
            .map_err(storage_error)
    }

    pub(crate) fn has_pair(&self, run: &Run, a: usize, b: usize) -> Result<bool, String> {
        self.db
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM search_comparisons
                     WHERE search_id = ?1 AND comparison_id = (
                         SELECT id FROM comparisons WHERE a = ?2 AND b = ?3
                         AND minimum = ?4 AND version = ?5
                     )
                 )",
            )
            .map_err(storage_error)?
            .query_row(
                params![
                    run.id,
                    bind_integer(a)?,
                    bind_integer(b)?,
                    run.minimum,
                    COMPARISON_VERSION
                ],
                |row| row.get(0),
            )
            .map_err(storage_error)
    }

    pub(crate) fn find_pair(
        &self,
        run: &Run,
        a: usize,
        b: usize,
    ) -> Result<Option<Vec<Overlap>>, String> {
        let a_id = bind_integer(a)?;
        let b_id = bind_integer(b)?;
        let cached = self
            .db
            .prepare_cached(
                "SELECT overlaps FROM comparisons WHERE a = ?1 AND b = ?2
                 AND minimum = ?3 AND version = ?4",
            )
            .map_err(storage_error)?
            .query_row(
                params![a_id, b_id, run.minimum, COMPARISON_VERSION],
                overlaps_from_row,
            )
            .optional()
            .map_err(storage_error)?;
        if cached.is_some() {
            return Ok(cached);
        }

        // A fresh path or filesystem identity can point to byte-for-byte unchanged media.
        let mut cached = self
            .db
            .prepare_cached(
                "SELECT c.overlaps FROM analyses AS current_a
                 CROSS JOIN analyses AS current_b
                 CROSS JOIN analyses AS old_a
                 CROSS JOIN analyses AS old_b
                 CROSS JOIN comparisons AS c
                 WHERE current_a.id = ?1 AND current_b.id = ?2
                   AND old_a.digest = current_a.digest AND old_a.version = ?5
                   AND old_b.digest = current_b.digest AND old_b.version = ?5
                   AND (old_a.id <> current_a.id OR old_b.id <> current_b.id)
                   AND current_a.warning IS NULL AND current_b.warning IS NULL
                   AND old_a.warning IS NULL AND old_b.warning IS NULL
                   AND c.a = old_a.id AND c.b = old_b.id AND c.minimum = ?3 AND c.version = ?4
                 LIMIT 1",
            )
            .map_err(storage_error)?
            .query_row(
                params![
                    a_id,
                    b_id,
                    run.minimum,
                    COMPARISON_VERSION,
                    ANALYSIS_VERSION
                ],
                overlaps_from_row,
            )
            .optional()
            .map_err(storage_error)?;
        if let Some(overlaps) = cached.as_mut() {
            for overlap in overlaps {
                overlap.a = a;
                overlap.b = b;
            }
        }
        Ok(cached)
    }

    pub(crate) fn save_pairs(&self, run: &Run, pairs: &[PairWrite]) -> Result<(), String> {
        if pairs.is_empty() {
            return Ok(());
        }
        let transaction = self.db.unchecked_transaction().map_err(storage_error)?;
        {
            let mut save = transaction
                .prepare_cached(
                    "INSERT INTO comparisons (a, b, minimum, version, overlaps)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (a, b, minimum, version) DO UPDATE SET last_used = unixepoch()
                     RETURNING id, overlaps IS NOT NULL",
                )
                .map_err(storage_error)?;
            let mut link = transaction
                .prepare_cached(
                    "INSERT INTO search_comparisons (search_id, comparison_id, has_matches)
                     VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
                )
                .map_err(storage_error)?;
            for pair in pairs {
                let overlaps = (!pair.overlaps.is_empty())
                    .then(|| json(&pair.overlaps))
                    .transpose()?;
                let (comparison_id, has_matches): (i64, bool) = save
                    .query_row(
                        params![
                            bind_integer(pair.a)?,
                            bind_integer(pair.b)?,
                            run.minimum,
                            COMPARISON_VERSION,
                            overlaps
                        ],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(storage_error)?;
                link.execute(params![run.id, comparison_id, has_matches])
                    .map_err(storage_error)?;
            }
        }
        transaction.commit().map_err(storage_error)
    }

    #[cfg(test)]
    fn save_pair(&self, run: &Run, a: usize, b: usize, overlaps: &[Overlap]) -> Result<(), String> {
        self.save_pairs(
            run,
            &[PairWrite {
                a,
                b,
                overlaps: overlaps.to_vec(),
            }],
        )
    }

    pub(crate) fn maintain(&self, now: u64) -> Result<(), String> {
        let Some(cutoff) = now.checked_sub(WEEK_SECONDS) else {
            return Ok(());
        };
        let cutoff = bind_integer(cutoff)?;
        let previous = self
            .db
            .query_row("SELECT last_run FROM maintenance WHERE id = 1", [], |row| {
                row.get::<_, i64>(0)
            })
            .optional()
            .map_err(storage_error)?;
        if previous.is_some_and(|last| last > cutoff) {
            return Ok(());
        }

        let transaction = self.db.unchecked_transaction().map_err(storage_error)?;
        transaction
            .execute("DELETE FROM searches WHERE status = 'cancelled'", [])
            .map_err(storage_error)?;
        transaction
            .execute(
                "DELETE FROM comparisons WHERE last_used < ?1 AND NOT EXISTS (
                     SELECT 1 FROM search_comparisons WHERE comparison_id = comparisons.id
                 )",
                [cutoff],
            )
            .map_err(storage_error)?;
        transaction
            .execute(
                "DELETE FROM analyses WHERE last_used < ?1 AND NOT EXISTS (
                     SELECT 1 FROM search_analyses WHERE analysis_id = analyses.id
                 )",
                [cutoff],
            )
            .map_err(storage_error)?;
        transaction
            .execute(
                "INSERT INTO maintenance (id, last_run) VALUES (1, ?1)
                 ON CONFLICT (id) DO UPDATE SET last_run = excluded.last_run",
                [bind_integer(now)?],
            )
            .map_err(storage_error)?;
        transaction.commit().map_err(storage_error)?;

        let (pages, free, page_size): (u64, u64, u64) = self
            .db
            .query_row(
                "SELECT p.page_count, f.freelist_count, s.page_size
                 FROM pragma_page_count AS p, pragma_freelist_count AS f, pragma_page_size AS s",
                [],
                |row| Ok((integer(row, 0)?, integer(row, 1)?, integer(row, 2)?)),
            )
            .map_err(storage_error)?;
        if free >= pages.div_ceil(4) && free.saturating_mul(page_size) >= MIN_RECLAIM_BYTES {
            self.db
                .execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")
                .map_err(storage_error)?;
        }
        Ok(())
    }
}

fn path_text(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("UTF-8 で表現できないパスです。{}", path.display()))
}

fn persist_progress(db: &Connection, run: &Run) -> Result<(), String> {
    let mounts = run.mounts.as_ref().map(json).transpose()?;
    require_pending_change(
        db.prepare_cached(
            "UPDATE searches SET stage = ?2, done = ?3, total = ?4, mounts = ?5, nested_mounts = ?6
             WHERE id = ?1 AND status = 'pending'",
        )
        .map_err(storage_error)?
        .execute(params![
            run.id,
            run.stage.db_value(),
            bind_integer(run.done)?,
            bind_integer(run.total)?,
            mounts,
            json(&run.nested_mounts)?
        ])
        .map_err(storage_error)?,
    )
}

fn insert_warning(db: &Connection, id: i64, warning: &str) -> Result<(), String> {
    db.prepare_cached(
        "INSERT INTO search_warnings (search_id, warning) VALUES (?1, ?2)
         ON CONFLICT DO NOTHING",
    )
    .map_err(storage_error)?
    .execute(params![id, warning])
    .map_err(storage_error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::MatchKind;

    fn video(path: &Path) -> Video {
        Video {
            id: 0,
            path: path.to_owned(),
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            duration: 3.2,
            width: 360,
            height: 240,
            fps: 24.0,
            bit_rate: 0,
            has_audio: false,
            video_index: 0,
            audio_index: None,
            identity: FileIdentity::read(path).unwrap(),
        }
    }

    fn add(store: &Store, run: &Run, path: &Path) -> usize {
        fs::write(path, b"video data").unwrap();
        let analysis = store
            .save_analysis(run, &video(path), b"digest", b"frames", None)
            .unwrap();
        store.link_analysis(run, analysis.video.id).unwrap();
        analysis.video.id
    }

    fn overlap(a: usize, b: usize) -> Overlap {
        Overlap {
            a,
            b,
            a_start: 0.0,
            b_start: 0.0,
            duration: 3.2,
            kind: MatchKind::Exact,
        }
    }

    #[test]
    fn restores_checkpoints_and_discovery_order_after_reopening_then_reconciles() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("app/search.sqlite");
        let paths = ["a.mp4", "b.mp4", "c.mp4"].map(|file| directory.path().join(file));
        let folders = [directory.path().to_owned()];
        let store = Store::open(&db).unwrap();
        let nested = directory.path().join("nested");
        let initial_mounts = BTreeMap::from([(nested.clone(), "nested signature".into())]);
        let mut run = store
            .start(&folders, 2.5, None, initial_mounts.clone())
            .unwrap();
        assert_eq!(
            store.pending().unwrap().unwrap().nested_mounts,
            initial_mounts
        );
        let [a, b, c] = paths.each_ref().map(|path| add(&store, &run, path));
        assert!(
            store
                .save_pairs(
                    &run,
                    &[
                        PairWrite {
                            a,
                            b,
                            overlaps: vec![overlap(a, b)]
                        },
                        PairWrite {
                            a,
                            b: 0,
                            overlaps: vec![]
                        },
                    ]
                )
                .is_err()
        );
        assert_eq!(store.pair_count(&run).unwrap(), 0);
        assert!(store.find_pair(&run, a, b).unwrap().is_none());
        store
            .save_pairs(
                &run,
                &[
                    PairWrite {
                        a: b,
                        b: c,
                        overlaps: vec![overlap(b, c)],
                    },
                    PairWrite {
                        a,
                        b,
                        overlaps: vec![],
                    },
                    PairWrite {
                        a,
                        b: c,
                        overlaps: vec![overlap(a, c)],
                    },
                ],
            )
            .unwrap();
        run.mounts = Some(vec![Some("mount identity".into())]);
        run.nested_mounts
            .insert(nested.join("branch"), "branch signature".into());
        let expected_nested_mounts = run.nested_mounts.clone();
        run.stage = Stage::Comparing;
        run.done = 3;
        run.total = 3;
        store.set_progress(&run).unwrap();
        drop(store);

        let store = Store::open(&db).unwrap();
        let run = store.pending().unwrap().unwrap();
        assert_eq!((run.stage, run.done, run.total), (Stage::Comparing, 3, 3));
        assert_eq!(run.folders, folders);
        assert_eq!(run.mounts, Some(vec![Some("mount identity".into())]));
        assert_eq!(run.nested_mounts, expected_nested_mounts);
        let pairs = |run| {
            store
                .result(run)
                .unwrap()
                .matches
                .iter()
                .map(|pair| (pair.a, pair.b))
                .collect::<Vec<_>>()
        };
        assert_eq!(pairs(&run), [(b, c), (a, c)]);
        assert!(store.has_pair(&run, a, b).unwrap());
        assert!(store.find_pair(&run, a, b).unwrap().unwrap().is_empty());
        let saved_a = store
            .find_analysis(&run, &paths[0], &FileIdentity::read(&paths[0]).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(saved_a.video.id, a);
        assert_eq!(saved_a.digest, b"digest");
        assert_eq!(store.frames(a).unwrap(), b"frames");

        fs::write(&paths[0], b"replacement data with different size").unwrap();
        let inventory = paths
            .iter()
            .map(|path| (path.clone(), FileIdentity::read(path).unwrap()))
            .collect();
        store
            .reconcile(&run, &inventory, &["warning".into()])
            .unwrap();
        assert_eq!(store.pair_count(&run).unwrap(), 1);
        assert!(store.has_pair(&run, b, c).unwrap());
        assert!(!store.has_pair(&run, a, b).unwrap());
        assert_eq!(pairs(&run), [(b, c)]);
        assert_eq!(store.result(&run).unwrap().warnings, ["warning"]);
        assert_eq!(store.result(&run).unwrap().videos.len(), 2);

        let replacement = store
            .save_analysis(&run, &video(&paths[0]), b"new", b"frames", None)
            .unwrap()
            .video
            .id;
        store.link_analysis(&run, replacement).unwrap();
        store
            .save_pair(&run, replacement, b, &[overlap(replacement, b)])
            .unwrap();
        store
            .save_pair(&run, replacement, b, &[overlap(replacement, b)])
            .unwrap();
        assert_eq!(pairs(&run), [(b, c), (replacement, b)]);
        store.complete(&run, 600).unwrap();

        let other = store.start(&folders, 3.0, None, BTreeMap::new()).unwrap();
        assert!(store.find_pair(&other, b, c).unwrap().is_none());
        assert!(store.complete(&run, 700).is_err());
        store.cancel(&other).unwrap();
        assert!(store.pending().unwrap().is_none());
        let completed = store.completed().unwrap().unwrap();
        assert_eq!(completed.completed_at, Some(600));
        assert_eq!(pairs(&completed), [(b, c), (replacement, b)]);
    }

    #[test]
    fn reuses_content_and_comparisons_when_file_identities_change() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("search.sqlite")).unwrap();
        let folders = [directory.path().to_owned()];
        let run = store.start(&folders, 1.0, None, BTreeMap::new()).unwrap();
        let create = |name: &str, data: &[u8]| {
            let path = directory.path().join(name);
            fs::write(&path, data).unwrap();
            let analysis = store
                .save_analysis(&run, &video(&path), data, b"frames", None)
                .unwrap();
            store.link_analysis(&run, analysis.video.id).unwrap();
            analysis.video.id
        };
        let a = create("a.mp4", b"source a");
        let b = create("b.mp4", b"source b");
        store.save_pair(&run, a, b, &[overlap(a, b)]).unwrap();
        let previous_a = store.find_content(b"source a").unwrap().unwrap();
        assert_eq!(previous_a.video.id, a);
        assert_eq!(store.frames(a).unwrap(), b"frames");

        let fresh_a = create("fresh-a.mp4", b"source a");
        let fresh_b = create("fresh-b.mp4", b"source b");
        let overlaps = store.find_pair(&run, fresh_a, fresh_b).unwrap().unwrap();
        assert_eq!((overlaps[0].a, overlaps[0].b), (fresh_a, fresh_b));
        assert!(store.find_pair(&run, fresh_b, fresh_a).unwrap().is_none());
        let different_conditions = Run {
            minimum: 2.0,
            ..run
        };
        assert!(
            store
                .find_pair(&different_conditions, fresh_a, fresh_b)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn retries_warning_bearing_analysis_in_a_new_search() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("search.sqlite")).unwrap();
        let folders = [directory.path().to_owned()];
        let previous = store.start(&folders, 1.0, None, BTreeMap::new()).unwrap();
        let a_path = directory.path().join("a.mp4");
        fs::write(&a_path, b"transient decode failure").unwrap();
        let a = video(&a_path);
        let failed = store
            .save_analysis(&previous, &a, b"a digest", &[], Some("decode warning"))
            .unwrap()
            .video
            .id;
        assert!(store.find_content(b"a digest").unwrap().is_none());
        assert_eq!(
            store
                .find_analysis(&previous, &a_path, &a.identity)
                .unwrap()
                .unwrap()
                .video
                .id,
            failed
        );
        store.link_analysis(&previous, failed).unwrap();
        let b_path = directory.path().join("b.mp4");
        let b = add(&store, &previous, &b_path);
        store.save_pair(&previous, failed, b, &[]).unwrap();
        store.complete(&previous, 1).unwrap();

        let fresh = store.start(&folders, 1.0, None, BTreeMap::new()).unwrap();
        assert!(
            store
                .find_analysis(&fresh, &a_path, &a.identity)
                .unwrap()
                .is_none()
        );
        let recovered = store
            .save_analysis(&fresh, &a, b"a digest", b"frames", None)
            .unwrap()
            .video
            .id;
        assert_ne!(recovered, failed);
        assert_eq!(
            store.find_content(b"a digest").unwrap().unwrap().video.id,
            recovered
        );
        assert!(store.find_pair(&fresh, recovered, b).unwrap().is_none());
        assert!(
            store
                .find_pair(&previous, failed, b)
                .unwrap()
                .unwrap()
                .is_empty()
        );
        let b = store
            .find_analysis(&fresh, &b_path, &FileIdentity::read(&b_path).unwrap())
            .unwrap()
            .unwrap()
            .video
            .id;
        store.link_analysis(&fresh, recovered).unwrap();
        store.link_analysis(&fresh, b).unwrap();
        store
            .save_pair(&fresh, recovered, b, &[overlap(recovered, b)])
            .unwrap();
        assert_eq!(store.result(&fresh).unwrap().matches.len(), 1);
        assert!(store.result(&fresh).unwrap().warnings.is_empty());

        let saved = store.completed().unwrap().unwrap();
        assert_eq!(saved.id, previous.id);
        let result = store.result(&saved).unwrap();
        assert_eq!(result.warnings, ["decode warning"]);
        assert!(result.matches.is_empty());
    }

    #[test]
    fn weekly_maintenance_prunes_cancelled_data_but_keeps_saved_and_pending_rows() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("search.sqlite")).unwrap();
        let folders = [directory.path().to_owned()];
        let completed = store.start(&folders, 1.0, None, BTreeMap::new()).unwrap();
        let a = add(&store, &completed, &directory.path().join("a.mp4"));
        let b = add(&store, &completed, &directory.path().join("b.mp4"));
        store.save_pair(&completed, a, b, &[overlap(a, b)]).unwrap();
        store.complete(&completed, 2).unwrap();

        let cancelled = store.start(&folders, 1.0, None, BTreeMap::new()).unwrap();
        let c = add(&store, &cancelled, &directory.path().join("c.mp4"));
        store.warn(&cancelled, "discard this warning").unwrap();
        store.cancel(&cancelled).unwrap();

        let pending = store.start(&folders, 1.0, None, BTreeMap::new()).unwrap();
        let d = add(&store, &pending, &directory.path().join("d.mp4"));
        store
            .db
            .execute_batch(
                "UPDATE analyses SET last_used = 1; UPDATE comparisons SET last_used = 1;",
            )
            .unwrap();
        store.maintain(WEEK_SECONDS + 2).unwrap();
        assert_eq!(store.completed().unwrap().unwrap().id, completed.id);
        assert_eq!(store.pending().unwrap().unwrap().id, pending.id);
        assert_eq!(store.result(&completed).unwrap().matches.len(), 1);
        assert!(store.result(&cancelled).unwrap().warnings.is_empty());
        assert!(store.frames(c).is_err());
        assert_eq!(store.frames(d).unwrap(), b"frames");

        store.cancel(&pending).unwrap();
        store.maintain(WEEK_SECONDS + 3).unwrap();
        assert_eq!(store.frames(d).unwrap(), b"frames");
        store.maintain(WEEK_SECONDS * 2 + 2).unwrap();
        assert!(store.frames(d).is_err());
    }
}
