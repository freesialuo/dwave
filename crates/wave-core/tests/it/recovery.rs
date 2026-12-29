use anyhow::Result;
use chrono::Utc;
use rusqlite::Connection;
use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use wave_core::store::{doctor, rebuild, CacheStatus, Store};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Result<Self> {
        let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("recovery-{}", rand::random::<u64>()));
        fs::create_dir(&directory)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self(directory))
    }

    fn source(&self) -> PathBuf {
        self.0.join("source.db")
    }

    fn destination(&self) -> PathBuf {
        self.0.join("out.db")
    }
}

#[test]
fn doctor_does_not_create_or_initialize_missing_inaccessible_or_invalid_stores() -> Result<()> {
    let files = Fixture::new()?;
    let path = files.source();
    assert_eq!(doctor(&path).status, CacheStatus::Missing);
    assert!(rebuild(&path, files.destination()).is_err());
    assert!(!path.exists());
    assert_eq!(doctor(&files.0).status, CacheStatus::Inaccessible);
    for contents in ["", "not a database file"] {
        fs::write(&path, contents)?;
        assert_eq!(doctor(&path).status, CacheStatus::Corrupt);
        assert!(rebuild(&path, files.destination()).is_err());
        assert!(!files.destination().exists());
        assert_eq!(fs::read_to_string(&path)?, contents);
    }
    Ok(())
}

#[test]
fn busy_and_unknown_schemas_are_not_reinitialized() -> Result<()> {
    let files = Fixture::new()?;
    let path = files.source();
    let db = Connection::open(&path)?;
    db.execute_batch("PRAGMA user_version=1; CREATE TABLE unrelated(value); BEGIN EXCLUSIVE")?;
    assert_eq!(doctor(&path).status, CacheStatus::Busy);
    assert!(rebuild(&path, files.destination()).is_err());
    db.execute_batch("ROLLBACK")?;
    assert!(rebuild(&path, files.destination()).is_err());
    db.execute_batch("PRAGMA user_version=999")?;
    assert_eq!(doctor(&path).status, CacheStatus::Unsupported);
    assert!(rebuild(&path, files.destination()).is_err());
    assert!(!files.destination().exists());
    Ok(())
}

#[test]
fn old_schema_is_only_migrated_in_the_destination() -> Result<()> {
    let files = Fixture::new()?;
    let path = files.source();
    let store = Store::open(&path)?;
    store.watch_add("example", Some("my note"), Utc::now())?;
    drop(store);
    Connection::open(&path)?.execute_batch(
        "DROP TABLE applied_baselines; DROP TABLE repo_listings; DROP TABLE watch_observations;
         DROP TABLE discovery_results; PRAGMA user_version=1;",
    )?;
    let before = fs::read(&path)?;
    let report = doctor(&path);
    assert_eq!(report.status, CacheStatus::Healthy, "{report:?}");
    assert_eq!(report.schema_version, Some(1));
    let recovery = rebuild(&path, files.destination())?;
    assert!(!recovery.partial, "{recovery:?}");
    assert!(recovery.schema_version > 1);
    assert_eq!(fs::read(&path)?, before);
    let new = Store::open(files.destination())?;
    assert_eq!(new.watchlist()?[0].note.as_deref(), Some("my note"));
    Ok(())
}

#[test]
fn existing_files_and_reserved_sidecars_are_never_reused() -> Result<()> {
    let files = Fixture::new()?;
    let path = files.source();
    let out = files.destination();
    drop(Store::open(&path)?);
    assert!(rebuild(&path, &path).is_err());
    for suffix in ["-wal", "-shm", "-journal"] {
        let reserved = files.0.join(format!("source.db{suffix}"));
        assert!(rebuild(&path, &reserved).is_err());
        let sidecar = files.0.join(format!("out.db{suffix}"));
        fs::write(&sidecar, "preserve me")?;
        assert!(rebuild(&path, &out).is_err());
        assert_eq!(fs::read_to_string(sidecar)?, "preserve me");
        assert!(!out.exists());
    }
    let occupied = files.0.join("occupied.db");
    fs::write(&occupied, "preserve me")?;
    assert!(rebuild(&path, &occupied).is_err());
    assert_eq!(fs::read_to_string(occupied)?, "preserve me");
    assert!(rebuild(&path, ":memory:").is_err());
    assert_eq!(doctor(&path).status, CacheStatus::Healthy);
    Ok(())
}

#[cfg(unix)]
#[test]
fn rebuild_requires_a_private_output_directory() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let files = Fixture::new()?;
    drop(Store::open(files.source())?);
    let shared = files.0.join("shared");
    fs::create_dir(&shared)?;
    let out = shared.join("out.db");
    for mode in [0o770, 0o707] {
        fs::set_permissions(&shared, fs::Permissions::from_mode(mode))?;
        assert!(rebuild(files.source(), &out).is_err());
        assert!(!out.exists());
    }
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o700))?;
    rebuild(files.source(), &out)?;
    assert_eq!(fs::metadata(out)?.permissions().mode() & 0o077, 0);
    Ok(())
}

#[test]
fn malformed_github_projections_are_not_copied_as_healthy_json() -> Result<()> {
    let files = Fixture::new()?;
    drop(Store::open(files.source())?);
    let db = Connection::open(files.source())?;
    for (key, body) in [
        ("applied:search:example", "{}"),
        ("applied:viewer:example", "{}"),
        ("applied:viewer", r#"{"login":"example"}"#),
        ("https://api.github.com/repos/org/project/issues/1", "{}"),
        (
            "https://api.github.com/repos/org/project/issues/1/timeline?per_page=100",
            "{}",
        ),
        ("https://api.github.com/repos/org/project/issues/2", "null"),
        (
            "https://api.github.com/repos/org/project/issues/3",
            r#"{"state":"open"}"#,
        ),
        (
            "https://api.github.com/repos/org/project/issues/3/timeline?per_page=100",
            "[]",
        ),
        ("activity:v1:org/project#1", "{}"),
        ("status:org/project#1", r#"{"status":{}}"#),
        ("health:org/project", r#"{"health":42}"#),
        ("applied:comments:example:org/project#1", "{}"),
        ("status:org/project#2", r#"{"status":null}"#),
        ("status:org/project#3", r#"{"retry":true}"#),
        (
            "applied:search:other",
            r#"{"login":"other","applications":[],"complete":true}"#,
        ),
        (
            "applied:comments:other:org/project#1",
            r#"{"applied_at":null}"#,
        ),
        ("https://api.github.com/example", "[]"),
    ] {
        db.execute(
            "INSERT INTO github_cache(url,body,fetched_at) VALUES (?1,?2,'2026-01-01T00:00:00Z')",
            [key, body],
        )?;
    }
    assert_eq!(doctor(files.source()).status, CacheStatus::Corrupt);
    let result = rebuild(files.source(), files.destination())?;
    assert!(result.partial);
    assert_eq!(result.recovered["github_cache"], 9);
    assert_eq!(doctor(files.destination()).status, CacheStatus::Healthy);
    Ok(())
}

#[test]
fn recovery_checks_repo_pages_catalogues_and_progress_by_key() -> Result<()> {
    let files = Fixture::new()?;
    drop(Store::open(files.source())?);
    let db = Connection::open(files.source())?;
    for program in ["bad", "good"] {
        let page = serde_json::to_string(&(
            program,
            wave_core::source::RepoQuery {
                limit: 20,
                page: 1,
                ..Default::default()
            },
        ))?;
        let key = |kind| serde_json::json!([kind, program, null, []]).to_string();
        for (key, valid, invalid) in [
            (page, r#"{"data":[]}"#, "{}"),
            (key("catalogue"), r#"{"data":[],"pages":1}"#, "{}"),
            (
                key("unfinished-catalogue"),
                r#"{"data":[],"pages":2,"generation":7}"#,
                r#"{"data":[]}"#,
            ),
            (key("catalogue-generation"), "7", "-1"),
            (
                format!("wave-absent-v2:{program}:org/project#1"),
                r#"{"repo":"org/project","number":1}"#,
                "{}",
            ),
            (
                format!("repo-recheck-v1:{program}:org/project"),
                r#"{"repo":"org/project","id":"example"}"#,
                "{}",
            ),
        ] {
            db.execute(
                "INSERT INTO repo_listings VALUES (?1, ?2, 1000)",
                [
                    key.as_str(),
                    if program == "good" { valid } else { invalid },
                ],
            )?;
        }
    }
    db.execute(
        "INSERT INTO repo_listings VALUES (?1, ?2, 1000)",
        [
            r#"["unfinished-catalogue","bad-overflow",null,[]]"#,
            r#"{"data":[],"pages":4294967295}"#,
        ],
    )?;
    assert_eq!(doctor(files.source()).status, CacheStatus::Corrupt);
    let result = rebuild(files.source(), files.destination())?;
    assert!(result.partial);
    assert_eq!(result.recovered["repo_listings"], 6);
    let copy = Connection::open(files.destination())?;
    assert!(!copy
        .prepare("SELECT 1 FROM repo_listings WHERE key LIKE '%bad%'")?
        .exists([])?);
    assert_eq!(doctor(files.destination()).status, CacheStatus::Healthy);
    Ok(())
}

const HISTORY: &str = r#"
    INSERT INTO snapshots VALUES
        (3,'former','2026-01-01T00:00:00Z','{"present":true,"wave_as_of":"2026-01-01T00:00:00Z","assignees":[]}'),
        (8,'former','2026-01-02T00:00:00Z','{"present":false,"wave_as_of":"2026-01-02T00:00:00Z","assignees":[]}');
    INSERT INTO watch_observations VALUES ('example', NULL, 1000);
    INSERT INTO discoveries VALUES ('view', 1000);
    INSERT INTO discovery_matches VALUES ('view','example',1000);
    INSERT INTO discovery_results VALUES ('view','example',0,0);
    INSERT INTO applied_baselines VALUES
        ('program',1,'user','{"search_as_of":"2026-01-02T00:00:00Z","applications":{},"remaining":4}');
"#;

#[test]
fn committed_wal_notes_history_and_baselines_survive_without_checkpointing_the_source() -> Result<()>
{
    let files = Fixture::new()?;
    let path = files.source();
    let store = Store::open(&path)?;
    let db = Connection::open(&path)?;
    store.watch_add("example", Some("important"), Utc::now())?;
    db.execute_batch(HISTORY)?;
    db.execute_batch("BEGIN IMMEDIATE; UPDATE watchlist SET note='uncommitted';")?;
    let main = fs::read(&path)?;
    let wal = files.0.join("source.db-wal");
    let before = fs::read(&wal)?;
    assert!(!before.is_empty());
    let report = doctor(&path);
    assert_eq!(report.status, CacheStatus::Healthy, "{report:?}");
    let recovery = rebuild(&path, files.destination())?;
    assert!(!recovery.partial, "{recovery:?}");
    assert_eq!(fs::read(&path)?, main);
    assert_eq!(fs::read(&wal)?, before);
    db.execute_batch("ROLLBACK")?;
    let new = Store::open(files.destination())?;
    assert_eq!(new.watchlist()?, store.watchlist()?);
    assert_eq!(
        serde_json::to_value(new.watch_log(None, None)?)?,
        serde_json::to_value(store.watch_log(None, None)?)?
    );
    for table in [
        "watch_observations",
        "discoveries",
        "discovery_matches",
        "discovery_results",
        "applied_baselines",
    ] {
        assert_eq!(recovery.recovered[table], 1);
    }
    Ok(())
}

#[test]
fn malformed_rows_are_reported_and_partial_listings_are_not_published() -> Result<()> {
    let files = Fixture::new()?;
    let store = Store::open(files.source())?;
    store.watch_add("example", Some("important"), Utc::now())?;
    let db = Connection::open(files.source())?;
    db.execute_batch(HISTORY)?;
    db.execute_batch(
        "INSERT INTO snapshots VALUES(5,'former','2026-01-01T01:00:00Z','{}');
         INSERT INTO watchlist VALUES('broken','unreadable time','bad');
         INSERT INTO watchlist VALUES('later','still readable','2026-01-02T00:00:00Z');
         INSERT INTO applied_baselines VALUES('program',2,'user','{}');
         INSERT INTO issues (id,raw_json,fetched_at) VALUES ('example','{',1000);
         INSERT INTO sync_state VALUES ('scope','{}',1000);
         INSERT INTO scope_membership VALUES ('scope',1,'example',0,1000,0);",
    )?;
    assert_eq!(doctor(files.source()).status, CacheStatus::Corrupt);
    let recovery = rebuild(files.source(), files.destination())?;
    assert!(recovery.partial);
    for table in [
        "watchlist",
        "snapshots",
        "issues",
        "scope_membership",
        "applied_baselines",
    ] {
        assert!(
            recovery.skipped.iter().any(|s| s.starts_with(table)),
            "{recovery:?}"
        );
    }
    let new = Store::open(files.destination())?;
    assert_eq!(new.watchlist()?.len(), 2);
    assert_eq!(new.watch_log(None, None)?.len(), 2);
    assert_eq!(new.stats()?.sync_scopes, 0);
    assert_eq!(recovery.recovered["applied_baselines"], 1);
    assert_eq!(doctor(files.destination()).status, CacheStatus::Healthy);
    Ok(())
}

#[test]
fn inconsistent_version_is_reported_without_ignoring_newer_tables() -> Result<()> {
    let files = Fixture::new()?;
    let store = Store::open(files.source())?;
    store.watch_add("example", Some("important"), Utc::now())?;
    let db = Connection::open(files.source())?;
    db.execute_batch(HISTORY)?;
    db.execute_batch("PRAGMA user_version=4")?;
    assert_eq!(doctor(files.source()).status, CacheStatus::Corrupt);
    let report = rebuild(files.source(), files.destination())?;
    assert!(report.partial, "{report:?}");
    assert!(report
        .source_issues
        .iter()
        .any(|s| s.contains("applied_baselines")));
    assert_eq!(report.recovered["applied_baselines"], 1);
    assert_eq!(doctor(files.destination()).status, CacheStatus::Healthy);
    Ok(())
}

#[test]
fn notes_on_both_sides_of_an_unreadable_leaf_are_recovered() -> Result<()> {
    let files = Fixture::new()?;
    let path = files.source();
    drop(Store::open(&path)?);
    let db = Connection::open(&path)?;
    db.execute_batch(
        "WITH RECURSIVE ids(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM ids WHERE i<200)
         INSERT INTO watchlist SELECT printf('item-%03d',i), printf('%01000d',i), '2026-01-01T00:00:00Z' FROM ids;"
    )?;
    let pages = db
        .prepare(
            "SELECT (pageno-1)*pgsize,ncell FROM dbstat
         WHERE name='watchlist' AND pagetype='leaf' ORDER BY path",
        )?
        .query_map([], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u16>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert!(pages.len() >= 3);
    let (offset, lost) = pages[pages.len() / 2];
    drop(db);
    let mut file = fs::OpenOptions::new().write(true).open(&path)?;
    file.seek(SeekFrom::Start(u64::from(offset)))?;
    file.write_all(&[0])?;
    drop(file);
    let report = rebuild(&path, files.destination())?;
    assert!(report.partial, "{report:?}");
    assert!(report.skipped.iter().any(|s| s.starts_with("watchlist")));
    let watches = Store::open(files.destination())?.watchlist()?;
    assert_eq!(watches.len(), 200 - usize::from(lost));
    assert_eq!(watches[0].issue_id, "item-001");
    assert_eq!(watches.last().unwrap().issue_id, "item-200");
    Ok(())
}

#[test]
fn broken_cache_pages_do_not_prevent_recovery_of_independent_history() -> Result<()> {
    let files = Fixture::new()?;
    let path = files.source();
    let store = Store::open(&path)?;
    store.watch_add("example", Some("important"), Utc::now())?;
    let db = Connection::open(&path)?;
    db.execute_batch(HISTORY)?;
    let page_size: u32 = db.pragma_query_value(None, "page_size", |r| r.get(0))?;
    let pages = db
        .prepare("SELECT rootpage FROM sqlite_schema WHERE name IN ('issues','github_cache')")?
        .query_map([], |r| r.get::<_, u32>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop((db, store));
    let mut file = fs::OpenOptions::new().write(true).open(&path)?;
    for page in pages {
        file.seek(SeekFrom::Start(u64::from((page - 1) * page_size)))?;
        file.write_all(&[0])?;
    }
    drop(file);
    let before = fs::read(&path)?;
    let diagnosis = doctor(&path);
    assert_eq!(diagnosis.status, CacheStatus::Corrupt, "{diagnosis:?}");
    let report = rebuild(&path, files.destination())?;
    assert!(report.partial);
    assert!(report.skipped.iter().any(|s| s.starts_with("issues")));
    assert!(report.skipped.iter().any(|s| s.starts_with("github_cache")));
    let new = Store::open(files.destination())?;
    assert_eq!(new.watchlist()?[0].note.as_deref(), Some("important"));
    assert_eq!(new.watch_log(None, None)?.len(), 2);
    assert_eq!(fs::read(&path)?, before);
    Ok(())
}

#[test]
fn rebuild_skips_unreadable_inspections_and_preserves_independent_scopes() -> Result<()> {
    let files = Fixture::new()?;
    let store = Store::open(files.source())?;
    let db = Connection::open(files.source())?;
    db.execute_batch(
        r#"INSERT INTO github_cache(url,body,fetched_at) VALUES
           ('inspection:v1:o/bad','{"repo":"o/bad","files":23}','2026-01-01T00:00:00Z');
           INSERT INTO issues(id,raw_json,fetched_at) VALUES
           ('good','{"id":"good"}',1000),('bad','{',1000),('unrelated','{',1000);
           INSERT INTO sync_state VALUES ('intact','{}',1000),('incomplete','{}',1000);
           INSERT INTO scope_membership VALUES
           ('intact',1,'good',0,1000,0),('incomplete',1,'good',0,1000,0),
           ('incomplete',1,'bad',1,1000,0);"#,
    )?;
    drop(db);
    drop(store);
    let diagnosis = doctor(files.source());
    assert!(diagnosis
        .problems
        .iter()
        .any(|s| s.contains("github_cache")));
    let report = rebuild(files.source(), files.destination())?;
    assert!(report.partial);
    assert_eq!(report.recovered["github_cache"], 0);
    assert_eq!(report.recovered["sync_state"], 1);
    assert_eq!(report.recovered["scope_membership"], 1);
    let db = Connection::open(files.destination())?;
    let scope: String = db.query_row("SELECT scope FROM scope_membership", [], |r| r.get(0))?;
    assert_eq!(scope, "intact");
    assert_eq!(doctor(files.destination()).status, CacheStatus::Healthy);
    Ok(())
}
