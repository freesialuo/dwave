//! Inspect a SQLite snapshot without initializing or migrating the source.
//! Never attach it to the writable database, or execute its schema there.
use super::{ScopeState, Store, MIGRATIONS};
use crate::watch::Snapshot;
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::types::ValueRef;
use rusqlite::{params_from_iter, Connection, ErrorCode, OpenFlags, Row};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CacheStatus {
    Healthy,
    Missing,
    Inaccessible,
    Busy,
    Corrupt,
    Unsupported,
}

impl fmt::Display for CacheStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&format!("{self:?}").to_ascii_lowercase())
    }
}

#[derive(Debug, Serialize)]
pub struct DoctorReport {
    pub status: CacheStatus,
    pub schema_version: Option<i64>,
    pub problems: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct RebuildReport {
    pub schema_version: i64,
    pub partial: bool,
    pub recovered: BTreeMap<String, u64>,
    pub source_issues: Vec<String>,
    pub skipped: Vec<String>,
}

fn status(error: &anyhow::Error) -> CacheStatus {
    if let Some(io) = error.downcast_ref::<std::io::Error>() {
        if io.kind() == ErrorKind::NotFound {
            return CacheStatus::Missing;
        }
    }
    match error
        .downcast_ref::<rusqlite::Error>()
        .and_then(|e| e.sqlite_error_code())
    {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => CacheStatus::Busy,
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => CacheStatus::Corrupt,
        _ => CacheStatus::Inaccessible,
    }
}

fn snapshot(path: &Path) -> Result<(Connection, i64)> {
    ensure!(
        path != Path::new(":memory:") && path.metadata()?.is_file(),
        "expected a cache file"
    );
    // immutable=1 would ignore committed changes still in the WAL. Use
    // SQLite locking and pin the same read transaction across all tables.
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_millis(250))?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; BEGIN")?;
    let version = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    Ok((db, version))
}

fn supported(version: i64) -> bool {
    (1..=MIGRATIONS.len() as i64).contains(&version)
}

/// Inspect only. Missing paths are never created and older schemas are
/// checked against the tables their version originally contained.
pub fn doctor(path: impl AsRef<Path>) -> DoctorReport {
    let mut report = DoctorReport {
        status: CacheStatus::Healthy,
        schema_version: None,
        problems: Vec::new(),
    };
    let mut inspect = || -> Result<()> {
        let (db, version) = snapshot(path.as_ref())?;
        report.schema_version = Some(version);
        if !supported(version) {
            report.status = if version == 0 {
                CacheStatus::Corrupt
            } else {
                CacheStatus::Unsupported
            };
            report
                .problems
                .push(format!("unrecognized cache schema version {version}"));
            return Ok(());
        }
        report.problems = integrity(&db)?;
        let scan = scan_tables(&db, version, None)?;
        report.problems.extend(scan.source_issues);
        report.problems.extend(scan.skipped);
        if !report.problems.is_empty() {
            report.status = CacheStatus::Corrupt;
        }
        Ok(())
    };
    if let Err(error) = inspect() {
        report.status = status(&error);
        report.problems.push(error.to_string());
    }
    report
}

fn integrity(db: &Connection) -> Result<Vec<String>> {
    let mut problems = vec![];
    let mut stmt = db.prepare("PRAGMA integrity_check")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    for row in rows {
        let message = row?;
        if message != "ok" {
            problems.push(message);
        }
    }
    if db.prepare("PRAGMA foreign_key_check")?.exists([])? {
        problems.push("foreign key violations".into());
    }
    Ok(problems)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn fresh_database(source: &Path, destination: &Path) -> Result<Connection> {
    let name = destination
        .file_name()
        .context("expected a destination filename")?;
    ensure!(
        destination != Path::new(":memory:"),
        "expected a file destination"
    );
    #[cfg(windows)]
    ensure!(
        !name.to_string_lossy().contains(':') && !name.to_string_lossy().ends_with([' ', '.']),
        "invalid destination filename"
    );
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = parent.canonicalize()?;
    // SQLite reopens the reserved name. On Unix an open handle alone
    // cannot prevent replacement in a directory writable by other users.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            parent.metadata()?.permissions().mode() & 0o022 == 0,
            "choose a destination directory without group or other write access"
        );
    }
    let path = parent.join(name);
    let source = source.canonicalize()?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let reserved = sidecar(&source, suffix);
        ensure!(
            !path
                .to_string_lossy()
                .eq_ignore_ascii_case(&reserved.to_string_lossy()),
            "destination is reserved for a cache sidecar"
        );
        let file = sidecar(&path, suffix);
        match fs::symlink_metadata(&file) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
            Ok(_) => bail!("destination sidecar already exists: {}", file.display()),
        }
    }
    // Reserve atomically, including against dangling symlinks. Do not let
    // SQLite interpret a filename as a URI or create a missing replacement.
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    // FILE_SHARE_READ | FILE_SHARE_WRITE, excluding rename and deletion
    // until SQLite holds the new file open.
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0x01 | 0x02);
    let _reservation = options
        .open(&path)
        .context("destination must be a new file")?;
    Ok(Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?)
}

/// Copy readable rows into a new, current-schema database. Report source
/// damage separately from rows skipped, e.g. a damaged index may be rebuilt
/// without losing any rows. Destination I/O and validation failures are fatal.
pub fn rebuild(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<RebuildReport> {
    let source = source.as_ref();
    let (db, version) = snapshot(source).map_err(|e| {
        let reason = status(&e);
        e.context(format!("source cache is {reason}"))
    })?;
    ensure!(
        supported(version),
        "unsupported cache schema version {version}"
    );
    ensure!(
        db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name IN
                    ('watchlist','snapshots','scope_membership','watch_observations','applied_baselines')")?
            .exists([])?,
        "unrecognized cache database"
    );
    let issues = match integrity(&db) {
        Ok(issues) => issues,
        Err(e) if status(&e) == CacheStatus::Corrupt => vec![e.to_string()],
        Err(e) => return Err(e),
    };
    let conn = fresh_database(source, destination.as_ref())?;
    // Use a rollback journal for a standalone output file, including when
    // rebuilding from an active WAL database. Store::open enables WAL later.
    let mut output = Store::initialize(conn, None)?;
    let tx = output.conn.transaction()?;
    let mut report = scan_tables(&db, version, Some(&tx))?;
    ensure!(!db.is_autocommit(), "source snapshot lost during recovery");
    report.source_issues.extend(issues);
    report.partial = !report.skipped.is_empty() || !report.source_issues.is_empty();
    tx.commit()?;
    drop(output);
    let checked = doctor(destination);
    ensure!(
        checked.status == CacheStatus::Healthy,
        "destination validation failed: {}",
        checked.problems.join(", ")
    );
    Ok(report)
}

struct Column {
    name: String,
    integer: bool,
    required: bool,
}

// A syntactically valid response can still break the next cache read.
// Use the same decoders as the readers, including legacy optional fields.
fn valid_github_body(key: &str, text: &str) -> bool {
    if key.starts_with("applied:search:") {
        return serde_json::from_str::<crate::applied::CachedSearch>(text).is_ok();
    }
    if key.starts_with("inspection:v1:") {
        return serde_json::from_str::<crate::inspect::Inspection>(text).is_ok();
    }
    if key.starts_with("activity:v1:") {
        return serde_json::from_str::<crate::github::activity::History>(text).is_ok();
    }
    let Ok(body) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    if key == "applied:viewer" || key.starts_with("applied:viewer:") {
        body["login"]
            .as_str()
            .is_some_and(|login| crate::applied::validate_login(login).is_ok())
    } else if key.starts_with("status:") {
        body["retry"] == true
            || body.get("status").is_some_and(|v| {
                v.is_null() || crate::github::GhIssueStatus::deserialize(v).is_ok()
            })
    } else if key.starts_with("health:") {
        body.get("health")
            .is_some_and(|v| v.is_null() || crate::health::RepoHealth::deserialize(v).is_ok())
    } else if key.starts_with("applied:comments:") {
        body.get("applied_at").is_some_and(|v| {
            v.is_null()
                || v.as_str()
                    .is_some_and(|at| DateTime::parse_from_rfc3339(at).is_ok())
        })
    } else {
        crate::github::valid_cached_page(key, &body)
    }
}

fn valid_text(table: &str, name: &str, text: &str, row: &Row<'_>) -> bool {
    match (table, name) {
        ("repo_listings", "raw_json") => row
            .get::<_, String>("key")
            .as_deref()
            .is_ok_and(|key| crate::engine::valid_repo_listing(key, text)),
        ("github_cache", "body") => row
            .get::<_, String>("url")
            .as_deref()
            .is_ok_and(|key| valid_github_body(key, text)),
        ("snapshots", "data") => serde_json::from_str::<Snapshot>(text).is_ok(),
        ("applied_baselines", "body") => crate::applied::valid_baseline(text),
        ("sync_state", "state_json") => serde_json::from_str::<ScopeState>(text).is_ok(),
        ("waves", "raw_json") => serde_json::from_str::<Vec<serde_json::Value>>(text).is_ok(),
        (_, "raw_json" | "body") => serde_json::from_str::<serde_json::Value>(text).is_ok(),
        (_, "added_at" | "taken_at" | "fetched_at") => text.parse::<DateTime<Utc>>().is_ok(),
        _ => true,
    }
}

// Borrow cells only after checking their storage class and text encoding.
// SQLite integrity_check alone does not catch invalid JSON or timestamps.
fn values<'a>(table: &str, columns: &[Column], row: &'a Row<'_>) -> Option<Vec<ValueRef<'a>>> {
    columns
        .iter()
        .enumerate()
        .map(|(i, column)| {
            // The first selected column is the source rowid.
            let value = row.get_ref(i + 1).ok()?;
            let valid = match value {
                ValueRef::Null => !column.required,
                ValueRef::Integer(n) => {
                    column.integer
                        && (column.name != "fetched_at"
                            || DateTime::from_timestamp_millis(n).is_some())
                }
                ValueRef::Text(bytes) => {
                    !column.integer
                        && valid_text(table, &column.name, std::str::from_utf8(bytes).ok()?, row)
                }
                _ => false,
            };
            valid.then_some(value)
        })
        .collect()
}

// A source scan can fail partway through a tree. Propagate destination
// errors immediately, but keep the readable rows on a source read error.
fn scan_direction(
    db: &Connection,
    sql: &str,
    mut visit: impl FnMut(&Row<'_>) -> Result<bool>,
) -> Result<Option<rusqlite::Error>> {
    let mut stmt = match db.prepare(sql) {
        Ok(stmt) => stmt,
        Err(e) => return Ok(Some(e)),
    };
    let mut rows = stmt.query([])?;
    loop {
        match rows.next() {
            Ok(Some(row)) if visit(row)? => (),
            Ok(_) => return Ok(None),
            Err(e) => return Ok(Some(e)),
        }
    }
}

fn scan_table(
    db: &Connection,
    schema: &Connection,
    table: &str,
    output: Option<&Connection>,
    report: &mut RebuildReport,
    damaged_scopes: &mut Option<BTreeSet<String>>,
) -> Result<()> {
    let columns = schema
        .prepare("SELECT name, type, [notnull] OR pk FROM pragma_table_info(?1) ORDER BY cid")?
        .query_map([table], |r| {
            Ok(Column {
                name: r.get(0)?,
                integer: r.get::<_, String>(1)? == "INTEGER",
                required: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let names = columns
        .iter()
        .map(|c| format!("[{}]", c.name))
        .collect::<Vec<_>>()
        .join(",");
    let placeholders = vec!["?"; columns.len()].join(",");
    let mut insert = output
        .map(|dest| {
            dest.prepare(&format!(
                "INSERT INTO {table} ({names}) VALUES ({placeholders})"
            ))
        })
        .transpose()?;
    let mut recovered = 0;
    let mut invalid = 0;
    let mut last_read = None;
    // Avoid secondary indexes. If a damaged leaf blocks the forward scan,
    // recover the readable suffix from the other end of the same snapshot.
    for order in ["ASC", "DESC"] {
        let sql = format!("SELECT rowid,{names} FROM {table} NOT INDEXED ORDER BY rowid {order}");
        let error = scan_direction(db, &sql, |row| {
            let id: i64 = row.get(0)?;
            if order == "ASC" {
                last_read = Some(id);
            } else if last_read.is_some_and(|last| id <= last) {
                return Ok(false);
            }
            let copied = match (values(table, &columns, row), &mut insert) {
                (None, _) => false,
                (Some(values), Some(insert)) => match insert.execute(params_from_iter(values)) {
                    Ok(_) => true,
                    Err(e) if e.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) => {
                        false
                    }
                    Err(e) => return Err(e).context("write destination cache"),
                },
                (Some(_), None) => true,
            };
            if copied {
                recovered += 1;
            } else {
                invalid += 1;
                if table == "scope_membership" {
                    if let Some(scopes) = damaged_scopes {
                        match row.get::<_, String>("scope") {
                            Ok(scope) => {
                                scopes.insert(scope);
                            }
                            Err(_) => *damaged_scopes = None,
                        }
                    }
                }
            }
            Ok(true)
        })?;
        let Some(error) = error else { break };
        if matches!(
            error.sqlite_error_code(),
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
        ) {
            return Err(error.into());
        }
        if order == "ASC" {
            if table == "scope_membership" {
                *damaged_scopes = None;
            }
            report
                .skipped
                .push(format!("{table}: unreadable rows ({error})"));
        }
        if output.is_none() || error.sqlite_error_code() != Some(ErrorCode::DatabaseCorrupt) {
            break;
        }
    }
    if invalid != 0 {
        report
            .skipped
            .push(format!("{table}: {invalid} invalid row(s)"));
    }
    report.recovered.insert(table.to_owned(), recovered);
    Ok(())
}

fn table_names(db: &Connection) -> Result<Vec<String>> {
    let mut tables = db.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT GLOB 'sqlite_*' ORDER BY rowid")?;
    let rows = tables.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn scan_tables(
    db: &Connection,
    version: i64,
    output: Option<&Connection>,
) -> Result<RebuildReport> {
    // Only our own SQL supplies identifiers and dependency order. The
    // version is a hint about expected tables, not a reason to discard
    // readable rows when a damaged header understates the version.
    let schema = Connection::open_in_memory()?;
    let (past, future) = MIGRATIONS.split_at(version as usize);
    for migration in past {
        schema.execute_batch(migration)?;
    }
    let expected = table_names(&schema)?;
    for migration in future {
        schema.execute_batch(migration)?;
    }
    let known = table_names(&schema)?;
    let actual = table_names(db)?;
    let mut report = RebuildReport {
        schema_version: MIGRATIONS.len() as i64,
        ..Default::default()
    };
    let unknown = actual.iter().filter(|name| !known.contains(name)).count();
    if unknown != 0 {
        report
            .skipped
            .push(format!("{unknown} unrecognized table(s)"));
    }
    // Foreign keys reject membership rows whose issue or state could not
    // be recovered. Only those scopes lose coverage unless the membership
    // table itself is unreadable and we cannot identify the affected scopes.
    let mut damaged_scopes = Some(BTreeSet::new());
    for table in known {
        if actual.contains(&table) {
            if !expected.contains(&table) {
                report
                    .source_issues
                    .push(format!("{table}: unexpected for schema version {version}"));
            }
            scan_table(
                db,
                &schema,
                &table,
                output,
                &mut report,
                &mut damaged_scopes,
            )?;
        } else if expected.contains(&table) {
            report.skipped.push(format!("{table}: missing table"));
            if table == "scope_membership" {
                damaged_scopes = None;
            }
        }
    }
    if let Some(output) = output {
        match damaged_scopes {
            Some(scopes) if scopes.is_empty() => return Ok(report),
            Some(scopes) => {
                let mut drop_scope = output.prepare("DELETE FROM sync_state WHERE scope = ?1")?;
                for scope in scopes {
                    drop_scope.execute([scope])?;
                }
            }
            None => {
                output.execute("DELETE FROM sync_state", [])?;
            }
        }
        for table in ["sync_state", "scope_membership"] {
            let count: i64 =
                output.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?;
            let count = u64::try_from(count)?;
            if report.recovered.insert(table.into(), count).unwrap_or(0) > count {
                report
                    .skipped
                    .push(format!("{table}: discarded incomplete listings"));
            }
        }
    }
    Ok(report)
}
