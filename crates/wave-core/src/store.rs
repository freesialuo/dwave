use crate::filter::{assigned, github_issue_number, has_pr, issue_time, repo_name};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

mod recovery;
pub use recovery::{doctor, rebuild, CacheStatus, DoctorReport, RebuildReport};

const SCHEMA: &str = "
CREATE TABLE programs (
    slug TEXT PRIMARY KEY NOT NULL,
    raw_json TEXT NOT NULL,
    fetched_at INTEGER NOT NULL
);
CREATE TABLE waves (
    program_id TEXT PRIMARY KEY NOT NULL,
    raw_json TEXT NOT NULL,
    fetched_at INTEGER NOT NULL
);
CREATE TABLE repos (
    program_id TEXT NOT NULL,
    name TEXT NOT NULL COLLATE NOCASE,
    id TEXT NOT NULL,
    fetched_at INTEGER NOT NULL,
    PRIMARY KEY (program_id, name)
);
CREATE TABLE issues (
    id TEXT PRIMARY KEY NOT NULL,
    program_id TEXT,
    repo_name TEXT COLLATE NOCASE,
    issue_number INTEGER,
    state TEXT,
    pending INTEGER,
    assigned INTEGER,
    has_pr INTEGER,
    points INTEGER,
    updated_at INTEGER,
    created_at INTEGER,
    raw_json TEXT,
    fetched_at INTEGER NOT NULL
);
CREATE INDEX issues_github ON issues(repo_name, issue_number, fetched_at);
CREATE INDEX issues_query ON issues(program_id, state, has_pr, pending, assigned, points);
CREATE INDEX issues_updated ON issues(program_id, updated_at);
CREATE INDEX issues_created ON issues(program_id, created_at);
CREATE INDEX issues_fetched ON issues(fetched_at);
CREATE TABLE sync_state (
    scope TEXT PRIMARY KEY NOT NULL,
    state_json TEXT NOT NULL,
    touched_at INTEGER NOT NULL
);
CREATE TABLE scope_membership (
    scope TEXT NOT NULL REFERENCES sync_state(scope) ON DELETE CASCADE,
    generation INTEGER NOT NULL,
    issue_id TEXT NOT NULL REFERENCES issues(id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    last_seen INTEGER NOT NULL,
    stale INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (scope, generation, issue_id)
);
CREATE INDEX membership_issue ON scope_membership(issue_id, stale);
CREATE INDEX membership_order ON scope_membership(scope, generation, stale, position);
CREATE TABLE discoveries (
    name TEXT PRIMARY KEY NOT NULL,
    observed_at INTEGER NOT NULL
);
CREATE TABLE discovery_matches (
    name TEXT NOT NULL REFERENCES discoveries(name) ON DELETE CASCADE,
    issue_id TEXT NOT NULL,
    first_seen INTEGER NOT NULL,
    PRIMARY KEY (name, issue_id)
);
CREATE TABLE watchlist (
    issue_id TEXT PRIMARY KEY NOT NULL,
    note TEXT,
    added_at TEXT NOT NULL
);
CREATE TABLE snapshots (
    id INTEGER PRIMARY KEY,
    issue_id TEXT NOT NULL,
    taken_at TEXT NOT NULL,
    data TEXT NOT NULL
);
CREATE INDEX snapshots_issue ON snapshots(issue_id, id);
CREATE TABLE github_cache (
    url TEXT PRIMARY KEY NOT NULL,
    etag TEXT,
    body TEXT NOT NULL,
    fetched_at TEXT NOT NULL,
    next TEXT
);";

const DISCOVERY_RESULTS: &str = "
CREATE TABLE discovery_results (
    name TEXT NOT NULL REFERENCES discoveries(name) ON DELETE CASCADE,
    issue_id TEXT NOT NULL,
    position INTEGER,
    delivered INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (name, issue_id)
);
CREATE INDEX discovery_results_order ON discovery_results(name, position);";

const WATCH_OBSERVATIONS: &str = "
CREATE TABLE watch_observations (
    issue_id TEXT PRIMARY KEY NOT NULL REFERENCES watchlist(issue_id) ON DELETE CASCADE,
    raw_json TEXT,
    fetched_at INTEGER NOT NULL
);";

// Cached Wave pages and ranked catalogues use distinct keys.
const REPO_LISTINGS: &str = "
CREATE TABLE repo_listings (
    key TEXT PRIMARY KEY NOT NULL,
    raw_json TEXT NOT NULL,
    fetched_at INTEGER NOT NULL
);";

const APPLIED_BASELINES: &str = "
CREATE TABLE applied_baselines (
    program_id TEXT NOT NULL,
    wave_number INTEGER NOT NULL,
    login TEXT NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (program_id, wave_number, login)
);";

const MIGRATIONS: &[&str] = &[
    SCHEMA,
    DISCOVERY_RESULTS,
    WATCH_OBSERVATIONS,
    REPO_LISTINGS,
    APPLIED_BASELINES,
    "CREATE INDEX issues_uuid ON issues(id COLLATE NOCASE, fetched_at DESC);",
];

pub struct Store {
    pub(crate) conn: Connection,
    path: Option<PathBuf>,
}

/// One page of a discovery, including the observation that selected it.
#[derive(Debug)]
pub struct DiscoveryPage {
    name: String,
    observed_at: i64,
    pub(crate) selected: HashSet<String>,
    pub(crate) total: u64,
}

#[derive(Debug, Clone)]
pub struct Cached<T> {
    pub data: T,
    pub fetched_at: DateTime<Utc>,
}

/// Older builds stored only the first page as an unmarked array.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "StoredSchedule")]
pub(crate) struct WaveSchedule {
    pub data: Vec<Value>,
    pub next_page: Option<u32>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredSchedule {
    Paged {
        data: Vec<Value>,
        next_page: Option<u32>,
    },
    Legacy(Vec<Value>),
}

impl From<StoredSchedule> for WaveSchedule {
    fn from(schedule: StoredSchedule) -> Self {
        match schedule {
            StoredSchedule::Paged { data, next_page } => Self { data, next_page },
            StoredSchedule::Legacy(data) => {
                let next_page = (data.len() >= crate::source::PAGE_LIMIT as usize).then_some(1);
                Self { data, next_page }
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ScopeState {
    pub generation: i64,
    /// The visible listing was built with Wave's own has-PR or no-PR
    /// predicate, so membership shows its classification even where a row has
    /// no PR link. Legacy incremental scans lost that even for an exact scope.
    #[serde(rename = "no_pr_verified", skip_serializing_if = "std::ops::Not::not")]
    pub pr_verified: bool,
    /// The application-filtered scope was last built or maintained with
    /// departures accounted for, even when Wave omits the history field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub applications_verified: bool,
    pub as_of: Option<DateTime<Utc>>,
    // Bounds on observations in the visible generation. A cursor can be
    // resumed much later, and an incremental refresh only revisits a prefix.
    pub first_request_at: Option<DateTime<Utc>>,
    pub last_page_at: Option<DateTime<Utc>>,
    pub full_at: Option<DateTime<Utc>>,
    pub high_water: Option<DateTime<Utc>>,
    pub estimated_requests: Option<u64>,
    pub total: Option<u64>,
    /// When a `limit=1` size probe set `total` and the estimate without a
    /// full sync having used it yet. The next full sync skips its own probe
    /// while this one is within the listing TTL.
    pub probed_at: Option<DateTime<Utc>>,
    pub run: Option<Scan>,
    /// The issues read and Wave's count when the last full or passthrough
    /// scan ended with fewer issues than Wave counted. Its rows stay visible
    /// but never as a complete listing, and the generation before it is not
    /// marked stale; the next complete full scan clears it.
    pub short: Option<(u64, u64)>,
    /// The issues read and Wave's count when a full or passthrough scan
    /// ended short by the same number of issues as the short scan before
    /// it: Wave counts more than it serves, so the listing is taken as
    /// complete (with a warning) instead of retried after every TTL.
    pub short_accepted: Option<(u64, u64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ScanKind {
    Pass,
    Full,
    Incremental,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Scan {
    pub kind: ScanKind,
    /// For increments of a scope with a PR predicate, remove the rows of the
    /// opposite partition first, then read the scope's own.
    /// Older scans have a cursor for neither partition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_pass: Option<bool>,
    /// For an application-filtered incremental scan, evict the opposite
    /// partition first. Cursors belong to exactly one partition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applications_pass: Option<bool>,
    pub generation: i64,
    pub cursor: Option<String>,
    pub position: i64,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub seen_cursors: BTreeSet<String>,
    pub fetched_at: Option<DateTime<Utc>>,
    pub high_water: Option<DateTime<Utc>>,
    /// The distinct rows of other programs that Wave served in this scan
    /// and that were dropped; Wave's count includes them.
    #[serde(default)]
    pub dropped_ids: BTreeSet<String>,
}

impl Scan {
    pub fn new(kind: ScanKind, state: &ScopeState) -> Self {
        let generation = match (&state.run, kind) {
            (_, ScanKind::Incremental) => state.generation,
            (Some(previous), _) => state.generation.max(previous.generation) + 1,
            (None, _) => state.generation + 1,
        };
        Self {
            generation,
            kind,
            pr_pass: None,
            applications_pass: None,
            cursor: None,
            position: 0,
            paused: false,
            seen_cursors: BTreeSet::new(),
            fetched_at: None,
            high_water: None,
            dropped_ids: BTreeSet::new(),
        }
    }
}

impl ScopeState {
    pub fn can_supersede(&self, current: &Self) -> bool {
        current.visible_as_of().is_none()
            || (self.run.is_none()
                && self
                    .first_request_at
                    .zip(current.last_page_at)
                    .is_some_and(|(start, observed)| start > observed))
    }

    pub fn visible_generation(&self) -> i64 {
        self.run
            .as_ref()
            .filter(|run| run.fetched_at.is_some())
            .map_or(self.generation, |run| run.generation)
    }

    pub fn visible_as_of(&self) -> Option<DateTime<Utc>> {
        self.run
            .as_ref()
            .and_then(|run| run.fetched_at)
            .or(self.as_of)
    }
}

#[derive(Debug, Serialize)]
pub struct CacheStats {
    pub programs: u64,
    pub waves: u64,
    pub repos: u64,
    pub repo_listings: u64,
    pub issues: u64,
    pub sync_scopes: u64,
    pub scope_memberships: u64,
    pub stale_memberships: u64,
    pub watchlist: u64,
    pub snapshots: u64,
    pub github_entries: u64,
    pub discoveries: u64,
}

#[derive(Debug, Serialize)]
pub struct PruneStats {
    pub programs: usize,
    pub waves: usize,
    pub repos: usize,
    pub repo_listings: usize,
    pub issues: usize,
    pub sync_scopes: usize,
    pub stale_memberships: usize,
    pub github_entries: usize,
    pub discoveries: usize,
}

pub(crate) struct ScopeLock {
    _file: Option<File>,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if path == Path::new(":memory:") {
            return Self::memory();
        }
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create cache directory {}", parent.display()))?;
        }
        let conn =
            Connection::open(path).with_context(|| format!("open cache {}", path.display()))?;
        let path = path.canonicalize().context("resolve cache database path")?;
        Self::initialize(conn, Some(path))
    }

    pub fn memory() -> Result<Self> {
        Self::initialize(Connection::open_in_memory()?, None)
    }

    fn initialize(mut conn: Connection, path: Option<PathBuf>) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(3))?;
        conn.pragma_update(None, "foreign_keys", true)?;
        if path.is_some() {
            conn.pragma_update(None, "journal_mode", "WAL")?;
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let version = version as usize;
        if version > MIGRATIONS.len() {
            bail!(
                "cache schema version {version} is newer than supported version {}",
                MIGRATIONS.len()
            );
        }
        for (index, migration) in MIGRATIONS.iter().enumerate().skip(version) {
            tx.execute_batch(migration)
                .with_context(|| format!("migrate cache to schema version {}", index + 1))?;
            tx.pragma_update(None, "user_version", i64::try_from(index + 1)?)?;
        }
        tx.commit()?;
        Ok(Self { conn, path })
    }

    pub(crate) fn lock_scope(&self, scope: &str, max_wait: Duration) -> Result<Option<ScopeLock>> {
        let Some(path) = &self.path else {
            return Ok(Some(ScopeLock { _file: None }));
        };
        // A stable hash makes the lock name consistent across processes and
        // avoids embedding search strings or path separators in filenames.
        let hash = scope.bytes().fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
        });
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".scope-{hash:016x}.lock"));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&name)
            .with_context(|| format!("open scope lock {}", Path::new(&name).display()))?;
        let start = Instant::now();
        loop {
            match FileExt::try_lock_exclusive(&file) {
                Ok(()) => return Ok(Some(ScopeLock { _file: Some(file) })),
                Err(error)
                    if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
                {
                    if start.elapsed() >= max_wait {
                        return Ok(None);
                    }
                    thread::sleep(
                        Duration::from_millis(25).min(max_wait.saturating_sub(start.elapsed())),
                    );
                }
                Err(error) => return Err(error).context("acquire cache scope lock"),
            }
        }
    }

    pub(crate) fn cached_program(&self, slug: &str) -> Result<Option<Cached<Value>>> {
        self.cached_metadata(
            "SELECT raw_json, fetched_at FROM programs WHERE slug = ?1",
            slug,
        )
    }

    pub(crate) fn save_program(&self, slug: &str, data: &Value, now: DateTime<Utc>) -> Result<()> {
        self.save_metadata(
            "INSERT INTO programs VALUES (?1, ?2, ?3)
             ON CONFLICT(slug) DO UPDATE SET raw_json=excluded.raw_json, fetched_at=excluded.fetched_at
             WHERE programs.fetched_at <= excluded.fetched_at",
            slug, data, now,
        )
    }

    pub(crate) fn cached_waves(&self, program_id: &str) -> Result<Option<Cached<WaveSchedule>>> {
        self.cached_metadata(
            "SELECT raw_json, fetched_at FROM waves WHERE program_id = ?1",
            program_id,
        )
    }

    pub(crate) fn save_waves(
        &self,
        program_id: &str,
        data: &WaveSchedule,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.save_metadata(
            "INSERT INTO waves VALUES (?1, ?2, ?3)
             ON CONFLICT(program_id) DO UPDATE SET raw_json=excluded.raw_json, fetched_at=excluded.fetched_at
             WHERE waves.fetched_at <= excluded.fetched_at",
            program_id, data, now,
        )
    }

    pub(crate) fn cached_repo_listing<T: DeserializeOwned>(
        &self,
        key: &str,
    ) -> Result<Option<Cached<T>>> {
        self.cached_metadata(
            "SELECT raw_json, fetched_at FROM repo_listings WHERE key = ?1",
            key,
        )
    }

    pub(crate) fn save_repo_listing<T: Serialize + ?Sized>(
        &self,
        key: &str,
        data: &T,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.save_metadata(
            "INSERT INTO repo_listings VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET raw_json=excluded.raw_json, fetched_at=excluded.fetched_at
             WHERE repo_listings.fetched_at <= excluded.fetched_at",
            key, data, now,
        )
    }

    /// Allocate the next refresh generation of one repository catalogue:
    /// above every generation its `counter`, complete, and progress rows
    /// hold, so a refresh that starts later always orders after one that
    /// started earlier, whatever the clock says.
    pub(crate) fn next_repo_generation(
        &mut self,
        counter: &str,
        rows: [&str; 2],
        now: DateTime<Utc>,
    ) -> Result<u64> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current: i64 = tx.query_row(
            "SELECT coalesce(max(CASE WHEN key = ?1 THEN CAST(raw_json AS INTEGER)
                                 ELSE json_extract(raw_json, '$.generation') END), 0)
             FROM repo_listings WHERE key IN (?1, ?2, ?3)",
            params![counter, rows[0], rows[1]],
            |row| row.get(0),
        )?;
        let next = current.max(0) + 1;
        tx.execute(
            "INSERT INTO repo_listings VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET raw_json=excluded.raw_json, fetched_at=excluded.fetched_at",
            params![counter, next.to_string(), now.timestamp_millis()],
        )?;
        tx.commit()?;
        Ok(next as u64)
    }

    /// Return the complete catalogue other readers will page through. If
    /// another process already published this generation or a newer one,
    /// read it in the same transaction as the conditional write. Two runs
    /// resuming one checkpoint may have seen different final pages.
    pub(crate) fn publish_repo_catalogue<T: Serialize + DeserializeOwned>(
        &self,
        key: &str,
        progress_key: &str,
        generation: u64,
        data: T,
        now: DateTime<Utc>,
    ) -> Result<Cached<T>> {
        let tx = self.conn.unchecked_transaction()?;
        let written = tx.execute(
            "INSERT INTO repo_listings VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET raw_json=excluded.raw_json, fetched_at=excluded.fetched_at
             WHERE coalesce(json_extract(repo_listings.raw_json, '$.generation'), 0)
                       < coalesce(json_extract(excluded.raw_json, '$.generation'), 0)",
            params![key, serde_json::to_string(&data)?, now.timestamp_millis()],
        )?;
        let published = if written != 0 {
            Cached {
                data,
                fetched_at: now,
            }
        } else {
            self.cached_repo_listing(key)?
                .context("published repository catalogue is missing")?
        };
        self.delete_repo_progress(progress_key, generation)?;
        tx.commit()?;
        Ok(published)
    }

    /// Progress can advance within one generation as more pages arrive.
    /// Rows from earlier builds have no generation and count as 0.
    pub(crate) fn save_repo_progress<T: Serialize + ?Sized>(
        &self,
        key: &str,
        data: &T,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.save_metadata(
            "INSERT INTO repo_listings VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET raw_json=excluded.raw_json, fetched_at=excluded.fetched_at
             WHERE coalesce(json_extract(repo_listings.raw_json, '$.generation'), 0)
                       < coalesce(json_extract(excluded.raw_json, '$.generation'), 0)
                OR (coalesce(json_extract(repo_listings.raw_json, '$.generation'), 0)
                        = coalesce(json_extract(excluded.raw_json, '$.generation'), 0)
                    AND coalesce(json_extract(repo_listings.raw_json, '$.pages'), 0)
                        < coalesce(json_extract(excluded.raw_json, '$.pages'), 0))",
            key,
            data,
            now,
        )
    }

    /// Delete the progress of refresh `generation` or an earlier one; a
    /// later refresh's progress stays.
    pub(crate) fn delete_repo_progress(&self, key: &str, generation: u64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM repo_listings
             WHERE key = ?1 AND coalesce(json_extract(raw_json, '$.generation'), 0) <= ?2",
            params![key, generation as i64],
        )?;
        Ok(())
    }

    /// Learn repository UUIDs from program-repository records.
    pub(crate) fn save_repo_ids(
        &mut self,
        program_id: &str,
        records: &[Value],
        now: DateTime<Utc>,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        for record in records {
            let repo = &record["repo"];
            let name = repo_name(record).filter(|name| !name.is_empty());
            let id = repo["id"].as_str().filter(|id| !id.is_empty());
            if let (Some(name), Some(id)) = (name, id) {
                write_repo_id(&tx, program_id, name, id, now)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn cached_metadata<T: DeserializeOwned>(
        &self,
        sql: &str,
        key: &str,
    ) -> Result<Option<Cached<T>>> {
        let row: Option<(String, i64)> = self
            .conn
            .query_row(sql, [key], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        row.map(|(raw, fetched_at)| read_cached(&raw, fetched_at))
            .transpose()
    }

    fn save_metadata<T: Serialize + ?Sized>(
        &self,
        sql: &str,
        key: &str,
        data: &T,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.conn.execute(
            sql,
            params![key, serde_json::to_string(data)?, now.timestamp_millis()],
        )?;
        Ok(())
    }

    pub fn cached_issue_status(&self, id: &str) -> Result<Option<Cached<Option<Value>>>> {
        let id = issue_key(&self.conn, id)?;
        let row: Option<(Option<String>, i64)> = self
            .conn
            .query_row(
                "SELECT raw_json, fetched_at FROM issues WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(raw, value)| {
            Ok(Cached {
                data: raw.as_deref().map(serde_json::from_str).transpose()?,
                fetched_at: timestamp(value)?,
            })
        })
        .transpose()
    }

    pub fn cached_issue(&self, id: &str) -> Result<Option<Cached<Value>>> {
        Ok(self.cached_issue_status(id)?.and_then(|cached| {
            cached.data.map(|issue| Cached {
                data: issue,
                fetched_at: cached.fetched_at,
            })
        }))
    }

    /// Last known GitHub identity, retained even when the issue disappears.
    pub fn cached_github_reference(&self, id: &str) -> Result<Option<(String, u64)>> {
        let id = issue_key(&self.conn, id)?;
        Ok(self
            .conn
            .query_row(
                "SELECT repo_name, issue_number FROM issues
             WHERE id = ?1 AND repo_name <> '' AND issue_number > 0",
                [id],
                |row| Ok((row.get(0)?, row.get::<_, i64>(1)? as u64)),
            )
            .optional()?)
    }

    pub fn cached_issue_by_github(&self, repo: &str, number: u64) -> Result<Option<Cached<Value>>> {
        let number = i64::try_from(number).context("GitHub issue number is too large")?;
        let row: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT raw_json, fetched_at FROM issues
                 WHERE repo_name = ?1 AND issue_number = ?2 AND raw_json IS NOT NULL
                 ORDER BY fetched_at DESC, id ASC LIMIT 1",
                params![repo, number],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(raw, value)| read_cached(&raw, value)).transpose()
    }

    /// The newest cached Wave record of `repo#number` that belongs to the
    /// program: its `waveProgramId` names the program, or, lacking one, the
    /// program it was cached under (if any) does.
    pub(crate) fn cached_program_issue_by_github(
        &self,
        program_id: &str,
        repo: &str,
        number: u64,
    ) -> Result<Option<Cached<Value>>> {
        let number = i64::try_from(number).context("GitHub issue number is too large")?;
        let row: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT raw_json, fetched_at FROM issues
                 WHERE repo_name = ?2 AND issue_number = ?3 AND raw_json IS NOT NULL
                   AND coalesce(json_extract(raw_json, '$.waveProgramId'), program_id, ?1) = ?1
                 ORDER BY fetched_at DESC, id ASC LIMIT 1",
                params![program_id, repo, number],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(raw, value)| read_cached(&raw, value)).transpose()
    }

    /// The Wave UUID cached for `repo#number` in the program: the newest
    /// record Wave still has, or else the newest one it no longer has.
    pub(crate) fn cached_issue_reference(
        &self,
        program_id: &str,
        repo: &str,
        number: u64,
    ) -> Result<Option<String>> {
        let number = i64::try_from(number).context("GitHub issue number is too large")?;
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM issues
             WHERE program_id = ?1 AND repo_name = ?2 AND issue_number = ?3
             ORDER BY raw_json IS NULL, fetched_at DESC, id ASC LIMIT 1",
                params![program_id, repo, number],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn upsert_issue(&mut self, issue: &Value, fetched_at: DateTime<Utc>) -> Result<()> {
        self.upsert_issue_for_program(issue, None, fetched_at)
    }

    pub(crate) fn upsert_issue_for_program(
        &mut self,
        issue: &Value,
        program_id: Option<&str>,
        fetched_at: DateTime<Utc>,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        write_issue(&tx, issue, program_id, fetched_at)?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_issue_missing(&mut self, id: &str, fetched_at: DateTime<Utc>) -> Result<()> {
        let id = issue_key(&self.conn, id)?;
        self.conn.execute(
            "INSERT INTO issues (id, fetched_at) VALUES (?1, ?2)
             ON CONFLICT(id) DO UPDATE SET raw_json=NULL, fetched_at=excluded.fetched_at
             WHERE issues.fetched_at <= excluded.fetched_at",
            params![id, fetched_at.timestamp_millis()],
        )?;
        Ok(())
    }

    pub(crate) fn repo_id(&self, program_id: &str, name: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM repos WHERE program_id = ?1 AND name = ?2",
                params![program_id, name],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// When the cached UUID of a repository was last learned or confirmed.
    pub(crate) fn repo_id_fetched_at(
        &self,
        program_id: &str,
        name: &str,
    ) -> Result<Option<DateTime<Utc>>> {
        let millis: Option<i64> = self
            .conn
            .query_row(
                "SELECT fetched_at FROM repos WHERE program_id = ?1 AND name = ?2",
                params![program_id, name],
                |row| row.get(0),
            )
            .optional()?;
        millis.map(timestamp).transpose()
    }

    /// The repository UUID recorded on the most recently cached Wave issue
    /// of `name` in the program, for issues cached without being listed,
    /// and when Wave served that issue.
    pub(crate) fn cached_issue_repo_id(
        &self,
        program_id: &str,
        name: &str,
    ) -> Result<Option<(String, DateTime<Utc>)>> {
        let row: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT coalesce(json_extract(raw_json, '$.repo.id'), json_extract(raw_json, '$.repoId')), fetched_at
                 FROM issues
                 WHERE repo_name = ?2 AND raw_json IS NOT NULL
                   AND (program_id = ?1 OR json_extract(raw_json, '$.waveProgramId') = ?1)
                   AND coalesce(json_extract(raw_json, '$.repo.id'), json_extract(raw_json, '$.repoId'), '') <> ''
                 ORDER BY fetched_at DESC, id ASC LIMIT 1",
                params![program_id, name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(id, millis)| Ok((id, timestamp(millis)?)))
            .transpose()
    }

    /// Record the UUID of one repository.
    pub(crate) fn save_repo_id(
        &mut self,
        program_id: &str,
        name: &str,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        write_repo_id(&self.conn, program_id, name, id, now)
    }

    pub(crate) fn scope_state(&self, scope: &str) -> Result<Option<ScopeState>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT state_json FROM sync_state WHERE scope = ?1",
                [scope],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw.as_deref().map(serde_json::from_str).transpose()?)
    }

    pub(crate) fn listing_scopes(&self) -> Result<Vec<(String, ScopeState)>> {
        let mut statement = self
            .conn
            .prepare("SELECT scope, state_json FROM sync_state ORDER BY scope")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.map(|row| {
            let (scope, state) = row?;
            Ok((scope, serde_json::from_str(&state)?))
        })
        .collect()
    }

    /// Pin comparisons across scopes and the corresponding membership reads.
    pub(crate) fn read_snapshot(&self) -> Result<rusqlite::Transaction<'_>> {
        Ok(self.conn.unchecked_transaction()?)
    }

    pub(crate) fn save_scope_state(
        &self,
        scope: &str,
        state: &ScopeState,
        now: DateTime<Utc>,
    ) -> Result<()> {
        write_scope_state(&self.conn, scope, state, now)
    }

    /// The opposite remote partition proves a departure even when the raw
    /// issue lacks explicit application history or a PR link.
    pub(crate) fn commit_departures(
        &mut self,
        scope: &str,
        program_id: &str,
        issues: &[Value],
        state: &ScopeState,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        write_scope_state(&tx, scope, state, now)?;
        for issue in issues {
            let id = write_issue(&tx, issue, Some(program_id), now)?;
            tx.execute(
                "UPDATE scope_membership SET stale = 1
                 WHERE scope = ?1 AND generation = ?2 AND issue_id = ?3",
                params![scope, state.generation, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Commit the page and cursor together and return the exact membership keys written.
    pub(crate) fn commit_page(
        &mut self,
        scope: &str,
        program_id: &str,
        issues: &[Value],
        (generation, position): (i64, i64),
        state: &ScopeState,
        now: DateTime<Utc>,
    ) -> Result<HashSet<String>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        write_scope_state(&tx, scope, state, now)?;
        let mut touched = HashSet::with_capacity(issues.len());
        for (offset, issue) in issues.iter().enumerate() {
            let id = write_issue(&tx, issue, Some(program_id), now)?;
            tx.execute(
                "INSERT INTO scope_membership(scope, generation, issue_id, position, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(scope, generation, issue_id) DO UPDATE SET last_seen=excluded.last_seen, stale=0",
                params![scope, generation, id, position + offset as i64, now.timestamp_millis()],
            )?;
            touched.insert(id.into_owned());
        }
        // "Generation" holds the last completed replacement. Leave its membership
        // intact during a partial scan, and mark departures only on completion.
        if state.run.is_none() && generation == state.generation && state.short.is_none() {
            tx.execute(
                "DELETE FROM scope_membership AS previous
                 WHERE previous.scope = ?1 AND previous.generation <> ?2
                   AND EXISTS (SELECT 1 FROM scope_membership AS current
                               WHERE current.scope = ?1 AND current.generation = ?2
                                 AND current.issue_id = previous.issue_id)",
                params![scope, generation],
            )?;
            tx.execute(
                "UPDATE scope_membership SET stale = 1 WHERE scope = ?1 AND generation <> ?2",
                params![scope, generation],
            )?;
        }
        tx.commit()?;
        Ok(touched)
    }

    pub(crate) fn scope_issues(&self, scope: &str, generation: i64) -> Result<Vec<Value>> {
        let mut statement = self.conn.prepare(
            "SELECT issues.raw_json FROM scope_membership AS member
             JOIN issues ON issues.id = member.issue_id
             WHERE member.scope = ?1 AND member.generation = ?2 AND member.stale = 0
               AND issues.raw_json IS NOT NULL
             ORDER BY member.position, member.issue_id",
        )?;
        let rows =
            statement.query_map(params![scope, generation], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    /// How many distinct issues generation `generation` of `scope` holds
    /// once the issues `ids` join it.
    pub(crate) fn scope_member_count(
        &self,
        scope: &str,
        generation: i64,
        ids: &[&str],
    ) -> Result<u64> {
        // Compare with existing membership using its original stored spelling.
        // On the final page two as-yet unstored spellings must count only once.
        let ids = ids
            .iter()
            .map(|id| {
                let logical = crate::engine::issue_identity(id);
                Ok(issue_key(&self.conn, &logical)?.into_owned())
            })
            .collect::<Result<Vec<_>>>()?;
        let count: i64 = self.conn.query_row(
            "SELECT count(*) FROM (
                 SELECT issue_id FROM scope_membership WHERE scope = ?1 AND generation = ?2
                 UNION SELECT value FROM json_each(?3))",
            params![scope, generation, serde_json::to_string(&ids)?],
            |row| row.get(0),
        )?;
        Ok(count as u64)
    }

    pub(crate) fn data_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))?)
    }

    pub(crate) fn scope_issues_by_id(
        &self,
        scope: &str,
        generation: i64,
        ids: &HashSet<String>,
    ) -> Result<Vec<Value>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT issues.raw_json FROM json_each(?3) AS ids
             CROSS JOIN scope_membership AS member
             CROSS JOIN issues ON issues.id = member.issue_id
             WHERE member.scope = ?1 AND member.generation = ?2 AND member.issue_id = ids.value
               AND member.stale = 0 AND issues.raw_json IS NOT NULL",
        )?;
        let rows = statement.query_map(
            params![scope, generation, serde_json::to_string(ids)?],
            |row| row.get::<_, String>(0),
        )?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    /// Hands out the page of new matches at `offset` and the size of the
    /// whole queue. An issue leaves the queue once it is delivered: when it
    /// is handed out, or, with `hold`, only when the caller settles it with
    /// [`Self::acknowledge_discovered`]. Until then every report hands a
    /// held issue out again, so a caller that fails, or loses a race with
    /// another report, cannot lose it.
    pub(crate) fn discover(
        &mut self,
        name: &str,
        ordered_matches: &[&str],
        offset: usize,
        limit: u32,
        hold: bool,
        now: DateTime<Utc>,
    ) -> Result<DiscoveryPage> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existed = tx
            .query_row("SELECT 1 FROM discoveries WHERE name = ?1", [name], |_| {
                Ok(())
            })
            .optional()?
            .is_some();
        // Order observations even when reports started in the same
        // millisecond or took the write lock in a different order.
        let observed_at: i64 = tx.query_row(
            "INSERT INTO discoveries VALUES (?1, ?2)
             ON CONFLICT(name) DO UPDATE SET observed_at=max(observed_at + 1, excluded.observed_at)
             RETURNING observed_at",
            params![name, now.timestamp_millis()],
            |row| row.get(0),
        )?;
        let previous = {
            let mut statement =
                tx.prepare("SELECT issue_id FROM discovery_matches WHERE name = ?1")?;
            let rows = statement.query_map([name], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<HashSet<_>>>()?
        };
        let matches: HashSet<_> = ordered_matches.iter().copied().collect();
        for id in ordered_matches.iter().filter(|id| !previous.contains(**id)) {
            tx.execute(
                "INSERT INTO discovery_matches VALUES (?1, ?2, ?3)",
                params![name, id, observed_at],
            )?;
            if existed {
                tx.execute(
                    "INSERT INTO discovery_results (name, issue_id) VALUES (?1, ?2)
                     ON CONFLICT(name, issue_id) DO UPDATE SET position=NULL, delivered=0",
                    params![name, id],
                )?;
            }
        }
        for id in previous.iter().filter(|id| !matches.contains(id.as_str())) {
            tx.execute(
                "DELETE FROM discovery_matches WHERE name = ?1 AND issue_id = ?2",
                params![name, id],
            )?;
            tx.execute(
                "UPDATE discovery_results SET delivered = 1 WHERE name = ?1 AND issue_id = ?2",
                params![name, id],
            )?;
        }

        // Page one begins a new report over undelivered matches. Keep the
        // positions of delivered entries while users read subsequent pages.
        // An entry that a report holds is not delivered, so it stays.
        if offset == 0 {
            tx.execute(
                "DELETE FROM discovery_results WHERE name = ?1 AND delivered = 1",
                [name],
            )?;
            tx.execute(
                "UPDATE discovery_results SET position = NULL WHERE name = ?1",
                [name],
            )?;
        }
        let mut position: i64 = tx.query_row(
            "SELECT coalesce(max(position) + 1, 0) FROM discovery_results WHERE name = ?1",
            [name],
            |row| row.get(0),
        )?;
        let queued = {
            let mut statement = tx.prepare(
                "SELECT issue_id FROM discovery_results
                 WHERE name = ?1 AND position IS NULL AND delivered = 0",
            )?;
            let rows = statement.query_map([name], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<HashSet<_>>>()?
        };
        for id in ordered_matches.iter().filter(|id| queued.contains(**id)) {
            tx.execute(
                "UPDATE discovery_results SET position = ?3 WHERE name = ?1 AND issue_id = ?2",
                params![name, id, position],
            )?;
            position += 1;
        }

        let start = i64::try_from(offset).unwrap_or(i64::MAX);
        let end = start.saturating_add(i64::from(limit));
        let range = params![name, start, end];
        let selected = {
            let mut statement = tx.prepare(
                "SELECT issue_id FROM discovery_results
                 WHERE name = ?1 AND position >= ?2 AND position < ?3 AND delivered = 0",
            )?;
            let rows = statement.query_map(range, |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<HashSet<_>>>()?
        };
        if !hold {
            tx.execute(
                "UPDATE discovery_results SET delivered = 1
                 WHERE name = ?1 AND position >= ?2 AND position < ?3",
                range,
            )?;
        }
        tx.commit()?;
        Ok(DiscoveryPage {
            name: name.to_owned(),
            observed_at,
            selected,
            total: u64::try_from(position)?,
        })
    }

    /// Marks issues that [`Self::discover`] handed out on hold as delivered:
    /// if one stopped matching and came back while the caller checked it,
    /// the new match belongs to a later report.
    pub(crate) fn acknowledge_discovered(
        &mut self,
        page: &DiscoveryPage,
        ids: &[&str],
    ) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for id in ids.iter().copied().filter(|id| page.selected.contains(*id)) {
            tx.execute(
                "UPDATE discovery_results SET delivered = 1 WHERE name = ?1 AND issue_id = ?2
                 AND EXISTS (SELECT 1 FROM discovery_matches
                             WHERE name = ?1 AND issue_id = ?2 AND first_seen <= ?3)",
                params![page.name, id, page.observed_at],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn stats(&self) -> Result<CacheStats> {
        let count = |table: &str| -> Result<u64> {
            let sql = format!("SELECT count(*) FROM {table}");
            let count: i64 = self.conn.query_row(&sql, [], |row| row.get(0))?;
            Ok(u64::try_from(count)?)
        };
        Ok(CacheStats {
            programs: count("programs")?,
            waves: count("waves")?,
            repos: count("repos")?,
            repo_listings: count("repo_listings")?,
            issues: count("issues WHERE raw_json IS NOT NULL")?,
            sync_scopes: count("sync_state")?,
            scope_memberships: count("scope_membership")?,
            stale_memberships: count("scope_membership WHERE stale = 1")?,
            watchlist: count("watchlist")?,
            snapshots: count("snapshots")?,
            github_entries: count("github_cache")?,
            discoveries: count("discoveries")?,
        })
    }

    pub fn prune(&mut self, older_than: DateTime<Utc>) -> Result<PruneStats> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cutoff = [older_than.timestamp_millis()];
        let stats = PruneStats {
            programs: tx.execute("DELETE FROM programs WHERE fetched_at < ?1", cutoff)?,
            waves: tx.execute("DELETE FROM waves WHERE fetched_at < ?1", cutoff)?,
            repos: tx.execute("DELETE FROM repos WHERE fetched_at < ?1", cutoff)?,
            repo_listings: tx.execute("DELETE FROM repo_listings WHERE fetched_at < ?1", cutoff)?,
            stale_memberships: tx.execute(
                "DELETE FROM scope_membership WHERE stale = 1 AND last_seen < ?1",
                cutoff,
            )?,
            sync_scopes: tx.execute("DELETE FROM sync_state WHERE touched_at < ?1", cutoff)?,
            issues: tx.execute(
                "DELETE FROM issues WHERE fetched_at < ?1
                   AND NOT EXISTS (SELECT 1 FROM watchlist WHERE watchlist.issue_id = issues.id)
                   AND NOT EXISTS (SELECT 1 FROM scope_membership
                                   WHERE scope_membership.issue_id = issues.id AND stale = 0)",
                cutoff,
            )?,
            github_entries: tx.execute(
                "DELETE FROM github_cache WHERE julianday(fetched_at) < julianday(?1)",
                [older_than.to_rfc3339()],
            )?,
            discoveries: tx.execute("DELETE FROM discoveries WHERE observed_at < ?1", cutoff)?,
        };
        tx.commit()?;
        Ok(stats)
    }
}

fn timestamp(value: i64) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp_millis(value).ok_or_else(|| anyhow!("invalid cache timestamp {value}"))
}

fn read_cached<T: DeserializeOwned>(raw: &str, value: i64) -> Result<Cached<T>> {
    Ok(Cached {
        data: serde_json::from_str(raw)?,
        fetched_at: timestamp(value)?,
    })
}

fn write_scope_state(
    conn: &Connection,
    scope: &str,
    state: &ScopeState,
    now: DateTime<Utc>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO sync_state VALUES (?1, ?2, ?3)
         ON CONFLICT(scope) DO UPDATE SET state_json=excluded.state_json, touched_at=excluded.touched_at",
        params![scope, serde_json::to_string(state)?, now.timestamp_millis()],
    )?;
    Ok(())
}

pub(crate) fn record_id(value: &Value) -> Result<&str> {
    value["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .context("Wave record has no ID")
}

/// Preserve an existing wire spelling and its membership references. UUIDs
/// compare case-insensitively; opaque non-UUID fixture/source IDs do not.
fn issue_key<'a>(conn: &Connection, id: &'a str) -> Result<Cow<'a, str>> {
    if !crate::engine::is_uuid(id) {
        return Ok(Cow::Borrowed(id));
    }
    let key: Option<String> = conn.query_row(
        "SELECT id FROM issues WHERE id = ?1 COLLATE NOCASE ORDER BY fetched_at DESC, id LIMIT 1",
        [id], |row| row.get(0),
    ).optional()?;
    Ok(key.map_or(Cow::Borrowed(id), Cow::Owned))
}

fn write_issue<'a>(
    conn: &Connection,
    issue: &'a Value,
    program_id: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Cow<'a, str>> {
    let id = issue_key(conn, record_id(issue)?)?;
    // Cursor pages can repeat a historical row. An explicit issue refresh
    // remains authoritative even if its upstream timestamp moved backwards.
    let from_listing = program_id.is_some();
    let program_id = issue["waveProgramId"].as_str().or(program_id);
    let repo_name = repo_name(issue);
    let repo_id = issue["repo"]["id"]
        .as_str()
        .or_else(|| issue["repoId"].as_str());
    let millis = |field| issue_time(issue, field).map(|value| value.timestamp_millis());
    let number = |field: &str| {
        issue[field]
            .as_u64()
            .and_then(|value| i64::try_from(value).ok())
    };
    conn.execute(
        "INSERT INTO issues VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(id) DO UPDATE SET program_id=coalesce(excluded.program_id, issues.program_id),
            repo_name=coalesce(excluded.repo_name, issues.repo_name),
            issue_number=coalesce(excluded.issue_number, issues.issue_number), state=excluded.state,
            pending=excluded.pending, assigned=excluded.assigned, has_pr=excluded.has_pr,
            points=excluded.points, updated_at=excluded.updated_at, created_at=excluded.created_at,
            raw_json=excluded.raw_json, fetched_at=excluded.fetched_at
         WHERE issues.fetched_at <= excluded.fetched_at
           AND (NOT ?14 OR issues.updated_at IS NULL OR excluded.updated_at IS NULL
                OR issues.updated_at <= excluded.updated_at)",
        params![
            id,
            program_id,
            repo_name,
            github_issue_number(issue).and_then(|n| i64::try_from(n).ok()),
            issue["state"].as_str(),
            number("pendingApplicationsCount"),
            assigned(issue),
            has_pr(issue),
            number("points"),
            millis("updatedAt"),
            millis("createdAt"),
            serde_json::to_string(issue)?,
            now.timestamp_millis(),
            from_listing,
        ],
    )?;
    if let (Some(program_id), Some(name), Some(repo_id)) = (program_id, repo_name, repo_id) {
        write_repo_id(conn, program_id, name, repo_id, now)?;
    }
    Ok(id)
}

fn write_repo_id(
    conn: &Connection,
    program_id: &str,
    name: &str,
    repo_id: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO repos VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(program_id, name) DO UPDATE SET id=excluded.id, fetched_at=excluded.fetched_at
         WHERE repos.fetched_at <= excluded.fetched_at",
        params![program_id, name, repo_id, now.timestamp_millis()],
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) use tests::TempDb;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A database in a fresh directory under the system temp dir, removed
    /// when dropped, so a test binary also runs from a read-only location.
    pub(crate) struct TempDb(PathBuf);

    impl TempDb {
        pub(crate) fn new(name: &str) -> Result<Self> {
            let dir = std::env::temp_dir().join(format!(
                "dwave-{name}-{}-{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }

        pub(crate) fn path(&self) -> PathBuf {
            self.0.join("cache.db")
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn catalogue_progress_orders_by_generation_and_pages_not_by_clock() -> Result<()> {
        let db = TempDb::new("repo-progress")?;
        let first = Store::open(db.path())?;
        let second = Store::open(db.path())?;
        // Every write lands in the same millisecond.
        let now = Utc::now();
        let progress =
            |generation: u64, pages: u32| json!({ "generation": generation, "pages": pages });
        let stored = |store: &Store| -> Result<Option<Value>> {
            Ok(store
                .cached_repo_listing::<Value>("progress")?
                .map(|cached| cached.data))
        };
        // Two runs resume the same checkpoint; the slower one, with fewer
        // pages, cannot take back the faster one's progress.
        first.save_repo_progress("progress", &progress(3, 1), now)?;
        first.save_repo_progress("progress", &progress(3, 4), now)?;
        second.save_repo_progress("progress", &progress(3, 2), now)?;
        assert_eq!(stored(&first)?, Some(progress(3, 4)));
        // An earlier refresh neither replaces nor deletes a later one.
        second.save_repo_progress("progress", &progress(2, 9), now)?;
        second.delete_repo_progress("progress", 2)?;
        assert_eq!(stored(&first)?, Some(progress(3, 4)));
        // A later refresh replaces it even with fewer pages.
        second.save_repo_progress("progress", &progress(4, 1), now)?;
        assert_eq!(stored(&first)?, Some(progress(4, 1)));
        first.delete_repo_progress("progress", 4)?;
        assert_eq!(stored(&second)?, None);
        // Rows from earlier builds have no generation: any refresh
        // supersedes them.
        first.save_repo_progress("progress", &json!({ "pages": 7 }), now)?;
        second.save_repo_progress("progress", &progress(1, 1), now)?;
        assert_eq!(stored(&first)?, Some(progress(1, 1)));
        first.save_repo_progress("progress", &json!({ "pages": 7 }), now)?;
        assert_eq!(stored(&first)?, Some(progress(1, 1)));
        drop((first, second));
        Ok(())
    }

    #[test]
    fn selected_listing_keeps_its_rows_during_a_generation_rollover() -> Result<()> {
        let path = std::env::current_exe()?
            .with_file_name(format!("listing-rollover-{}.db", rand::random::<u64>()));
        let reader = Store::open(&path)?;
        let mut writer = Store::open(&path)?;
        let now = Utc::now();
        let first = ScopeState {
            as_of: Some(now),
            generation: 1,
            ..ScopeState::default()
        };
        let old = json!({"id": "old", "title": "needle"});
        writer.commit_page(
            "broad",
            "program",
            std::slice::from_ref(&old),
            (1, 0),
            &first,
            now,
        )?;
        let second = ScopeState {
            generation: 2,
            ..first.clone()
        };
        let new = json!({"id": "new", "title": "needle"});
        let snapshot = reader.read_snapshot()?;
        let (scope, state) = reader.listing_scopes()?.pop().unwrap();
        writer.commit_page(
            "broad",
            "program",
            std::slice::from_ref(&new),
            (2, 0),
            &second,
            now,
        )?;
        let rows = reader.scope_issues(&scope, state.visible_generation())?;
        snapshot.commit()?;
        assert_eq!(state, first);
        assert_eq!(rows, [old]);
        let state = reader.scope_state("broad")?.unwrap();
        let rows = reader.scope_issues("broad", state.visible_generation())?;
        assert_eq!(state, second);
        assert_eq!(rows, [new]);
        Ok(())
    }

    #[test]
    fn legacy_scope_timestamps_cannot_establish_cross_scope_order() -> Result<()> {
        let legacy: ScopeState =
            serde_json::from_str(r#"{"generation":1,"as_of":"2026-11-24T16:00:00Z"}"#)?;
        let observed = legacy.as_of.unwrap();
        let prefix = ScopeState {
            last_page_at: Some(observed),
            ..legacy.clone()
        };
        let candidate = ScopeState {
            first_request_at: Some(observed + chrono::TimeDelta::seconds(1)),
            ..legacy.clone()
        };
        assert!(legacy.can_supersede(&ScopeState::default()));
        assert!(!legacy.can_supersede(&prefix));
        assert!(!candidate.can_supersede(&legacy));
        assert!(candidate.can_supersede(&prefix));
        let same_instant = ScopeState {
            first_request_at: Some(observed),
            ..candidate
        };
        assert!(!same_instant.can_supersede(&prefix));
        Ok(())
    }

    /// A discovery named `q` whose baseline is taken, on two connections.
    fn discovery(db: &TempDb) -> Result<(Store, Store, DateTime<Utc>)> {
        let path = db.path();
        let mut first = Store::open(&path)?;
        let second = Store::open(&path)?;
        let now = Utc::now();
        first.discover("q", &[], 0, 20, false, now)?;
        Ok((first, second, now))
    }

    /// Checks the first page of a report of `q` and returns it for settlement.
    fn first_page(
        store: &mut Store,
        matches: &[&str],
        hold: bool,
        expected: &[&str],
    ) -> Result<DiscoveryPage> {
        let page = store.discover("q", matches, 0, 20, hold, Utc::now())?;
        assert_eq!(
            page.selected,
            expected.iter().map(|id| id.to_string()).collect()
        );
        Ok(page)
    }

    #[test]
    fn overlapping_held_discoveries_never_lose_an_issue() -> Result<()> {
        let db = TempDb::new("discovery-overlap")?;
        let (mut first, mut second, _) = discovery(&db)?;
        // Two new matches, which the first run hands to its check.
        let both = ["x", "y"];
        let a = first_page(&mut first, &both, true, &both)?;
        // A second run starts its first page meanwhile: the held issues are
        // not delivered yet, so its cleanup leaves them, and it reports
        // them too.
        let b = first_page(&mut second, &both, true, &both)?;
        // The first run settles one issue and could not check the other.
        first.acknowledge_discovered(&a, &["y"])?;
        first_page(&mut second, &both, true, &["x"])?;
        // The second run settles both of its own: one is gone already.
        second.acknowledge_discovered(&b, &both)?;
        first_page(&mut first, &both, true, &[])?;
        first_page(&mut second, &both, false, &[])?;

        // A report without a hold delivers at once, as it always did, also
        // what another one holds; the late acknowledgement changes nothing.
        let all = ["x", "y", "z"];
        let held = first_page(&mut first, &all, true, &["z"])?;
        first_page(&mut second, &all, false, &["z"])?;
        first_page(&mut second, &all, false, &[])?;
        first.acknowledge_discovered(&held, &["z"])?;
        first_page(&mut first, &all, true, &[])?;
        Ok(())
    }

    #[test]
    fn a_late_acknowledgement_cannot_consume_a_new_match_of_the_same_issue() -> Result<()> {
        let db = TempDb::new("discovery-reentry")?;
        let (mut first, mut second, now) = discovery(&db)?;
        // Two reports can start in the same millisecond. The first one
        // holds both issues while the other sees x leave and match again.
        let matches = ["x", "y"];
        let held = first.discover("q", &matches, 0, 20, true, now)?;
        second.discover("q", &["y"], 0, 20, true, now)?;
        second.discover("q", &matches, 0, 20, true, now)?;
        // The second check failed. Only y still belongs to the first one.
        first.acknowledge_discovered(&held, &matches)?;
        first_page(&mut second, &matches, true, &["x"])?;
        Ok(())
    }

    #[test]
    fn a_held_discovery_that_never_acknowledges_hands_its_issues_out_again() -> Result<()> {
        let db = TempDb::new("discovery-crash")?;
        let (mut first, second, now) = discovery(&db)?;
        drop(second);
        let all = ["x", "y", "z"];
        first_page(&mut first, &all, true, &all)?;
        // The run dies before it settles anything. The next one, on a new
        // connection, starts over with all of them.
        let path = first.path.clone().unwrap();
        drop(first);
        let mut next = Store::open(path)?;
        let page = |store: &mut Store, offset, hold| {
            store.discover("q", &["x", "y", "z"], offset, 2, hold, now)
        };
        let first = page(&mut next, 0, true)?;
        assert_eq!((first.selected.len(), first.total), (2, 3));
        assert!(first.selected.contains("x") && first.selected.contains("y"));
        // It settles one issue of its page and leaves the other. The next
        // page follows the same queue.
        // Passing the ID of another page must not settle that page.
        next.acknowledge_discovered(&first, &["x", "z"])?;
        let second = page(&mut next, 2, true)?;
        assert_eq!(second.selected, HashSet::from(["z".to_owned()]));
        assert_eq!(second.total, 3);
        next.acknowledge_discovered(&second, &["z"])?;
        assert!(page(&mut next, 2, true)?.selected.is_empty());
        // The next report is about what is left.
        let left = page(&mut next, 0, true)?;
        assert_eq!(
            (left.selected, left.total),
            (HashSet::from(["y".to_owned()]), 1)
        );
        // An issue that stops matching while it is held leaves the queue.
        let empty = next.discover("q", &["x", "z"], 0, 2, true, now)?;
        assert_eq!((empty.selected.len(), empty.total), (0, 0));
        Ok(())
    }
}
