//! `dwave awards diff`: compare two saved reconciliation reports without
//! opening the cache or making a request.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    path::Path,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Number, Value};
use wave_core::engine::IssueReference;

use crate::{
    render::{clean, Report, View},
    usage, wave_time,
};

const CATEGORIES: [&str; 4] = ["awarded", "completed_unconfirmed", "open", "ambiguous"];

/// Issues are matched by lower-case repository and number.
type Key = (String, u64);

/// One application of a validated snapshot.
struct Row {
    repo: String,
    category: &'static str,
    reason: Value,
    /// Set only for a confirmed award, including zero.
    award: Option<Number>,
    evidence_url: Value,
    pr_url: Value,
}

struct Snapshot {
    program: String,
    login: String,
    wave_number: u64,
    as_of: Option<DateTime<Utc>>,
    rows: BTreeMap<Key, Row>,
}

impl Snapshot {
    fn read(path: &Path) -> Result<Self> {
        let raw = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        if raw.starts_with(&[0xff, 0xfe]) || raw.starts_with(&[0xfe, 0xff]) {
            return Err(usage(anyhow!(
                "{}: UTF-16 report. Resave the file as UTF-8, or redirect the export with PowerShell 7.4 or later",
                path.display()
            )));
        }
        let json = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw);
        serde_json::from_slice(json)
            .map_err(|error| anyhow!("not a single JSON document ({error})"))
            .and_then(|report| Self::parse(&report))
            .map_err(|error| {
                usage(anyhow!(
                    "{}: {error:#}. Save each report with `dwave applied --wave N --reconcile --json`",
                    path.display()
                ))
            })
    }

    fn parse(report: &Value) -> Result<Self> {
        ensure!(report["schema"] == "dwave/v1", "not a dwave/v1 report");
        let meta = &report["meta"];
        let applications = &meta["applications"];
        let summary = &applications["reconciliation"];
        ensure!(summary.is_object(), "not a reconciliation report");
        match meta["partial"].as_bool() {
            Some(false) => {}
            Some(true) => bail!(
                "the report is partial, so its awards cannot be compared. Refresh it with --fresh and save it again once meta.partial is false"
            ),
            None => bail!("meta.partial is missing"),
        }
        let text = |value: &Value, name: &str| {
            value
                .as_str()
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .with_context(|| format!("{name} is missing"))
        };
        let data = report["data"].as_array().context("data is not a list")?;
        let mut rows = BTreeMap::new();
        for record in data {
            let (key, row) = parse_row(record)?;
            let label = format!("{}#{}", row.repo, key.1);
            ensure!(
                rows.insert(key, row).is_none(),
                "{label} is listed more than once"
            );
        }
        // One line of NDJSON is a valid envelope holding a single record.
        for category in CATEGORIES {
            let listed = rows.values().filter(|row| row.category == category).count();
            ensure!(
                summary[category].as_u64() == Some(listed as u64),
                "the summary does not match the {category} records, so the report is incomplete or was edited"
            );
        }
        Ok(Self {
            program: text(&meta["program"], "meta.program")?,
            login: text(&applications["login"], "meta.applications.login")?,
            wave_number: summary["wave_number"]
                .as_u64()
                .context("the resolved wave number is missing")?,
            as_of: wave_time(&meta["as_of"]),
            rows,
        })
    }
}

fn parse_row(record: &Value) -> Result<(Key, Row)> {
    let reference = record["repo"]
        .as_str()
        .zip(record["number"].as_u64())
        .and_then(
            |(repo, number)| match IssueReference::parse(&format!("{repo}#{number}")) {
                Ok(IssueReference::GitHub(repo, number)) => Some((repo, number)),
                _ => None,
            },
        );
    let (repo, number) = reference.context("a record has no valid repo and issue number")?;
    let category = CATEGORIES
        .into_iter()
        .find(|category| record["reconciliation"] == *category)
        .with_context(|| format!("{repo}#{number} has no known reconciliation category"))?;
    let award = match (&record["points_earned"], category) {
        (Value::Number(points), "awarded") => Some(points.clone()),
        (_, "awarded") => bail!("{repo}#{number} is awarded without a points_earned number"),
        _ => None,
    };
    let row = Row {
        category,
        reason: record["reconciliation_reason"].clone(),
        award,
        evidence_url: record["evidence_url"].clone(),
        pr_url: record["pr_url"].clone(),
        repo,
    };
    Ok(((row.repo.to_ascii_lowercase(), number), row))
}

/// `100` and `100.0` are the same award.
fn same_points(left: &Number, right: &Number) -> bool {
    // Only compare across representations when the floating-point value is
    // exactly the integer. Converting the integer to f64 can lose low bits.
    let integer = |n: &Number| {
        n.as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
    };
    match (integer(left), integer(right)) {
        (Some(a), Some(b)) => a == b,
        (None, None) => left == right,
        (a, b) => {
            let float = if a.is_none() { left } else { right }.as_f64().unwrap();
            float.fract() == 0.0 && Some(float as i128) == a.or(b)
        }
    }
}

/// `program` is an explicit `--program`, which must match the reports.
pub(crate) fn diff(before: &Path, after: &Path, program: Option<&str>) -> Result<Report> {
    let (old, new) = (Snapshot::read(before)?, Snapshot::read(after)?);
    let same_scope = |name: &str, left: &str, right: &str| {
        if left.eq_ignore_ascii_case(right) {
            return Ok(());
        }
        Err(usage(anyhow!(
            "the reports are for different {name}s ({left} and {right}). Compare two reports for the same account, program and wave"
        )))
    };
    same_scope("account", &old.login, &new.login)?;
    same_scope("program", &old.program, &new.program)?;
    same_scope(
        "wave",
        &old.wave_number.to_string(),
        &new.wave_number.to_string(),
    )?;
    if let Some(program) = program.filter(|slug| !slug.eq_ignore_ascii_case(&new.program)) {
        return Err(usage(anyhow!(
            "--program {program} does not match the reports, which are for {}",
            new.program
        )));
    }

    let mut changes = Vec::new();
    let mut unresolved = Vec::new();
    let mut unchanged = 0;
    let keys: BTreeSet<_> = old.rows.keys().chain(new.rows.keys()).collect();
    for key in keys {
        let (was, now) = (old.rows.get(key), new.rows.get(key));
        let Some(shown) = now.or(was) else { continue };
        let from = was.and_then(|row| row.award.as_ref());
        let to = now.and_then(|row| row.award.as_ref());
        let link = |field: fn(&Row) -> &Value| {
            [now, was]
                .into_iter()
                .flatten()
                .map(field)
                .find(|url| url.is_string())
        };
        let mut record = json!({
            "repo": shown.repo, "number": key.1,
            "evidence_url": link(|row| &row.evidence_url), "pr_url": link(|row| &row.pr_url),
        });
        match (from, to) {
            (Some(from), Some(to)) if same_points(from, to) => unchanged += 1,
            (_, Some(to)) => {
                let kind = if from.is_some() {
                    "award_corrected"
                } else {
                    "award_recorded"
                };
                record["type"] = json!(kind);
                record["from"] = json!(from);
                record["to"] = json!(to);
                record["previous"] = json!(was.map_or("missing", |row| row.category));
                changes.push(record);
            }
            // Neither an absent row nor uncertain evidence revokes an award.
            (Some(_), None) | (None, None) if now.is_none() || from.is_some() => {
                record["last_confirmed"] = json!(from);
                record["status"] = json!(now.map_or("missing", |row| row.category));
                record["reason"] = json!(now.map(|row| &row.reason));
                unresolved.push(record);
            }
            _ => {}
        }
    }

    let mut warnings = Vec::new();
    if !unresolved.is_empty() {
        warnings.push(format!(
            "{} issue(s) in the first report have no confirmed award or no record in the second. This does not show that points were lost. Save a new report with --fresh and compare again",
            unresolved.len()
        ));
    }
    if old.as_of.zip(new.as_of).is_some_and(|(old, new)| new < old) {
        warnings.push(
            "the second report uses an older GitHub application search. Wave award observations are dated separately by each row's wave_fetched_at".to_owned(),
        );
    }
    let mut report =
        Report::new(View::Awards, Value::Array(changes), new.as_of).program(&new.program);
    report.meta.partial = !unresolved.is_empty();
    report.meta.warnings = warnings;
    report.meta.awards = Some(json!({
        "login": new.login, "wave_number": new.wave_number,
        "before_as_of": old.as_of, "after_as_of": new.as_of,
        "unchanged": unchanged, "unresolved": unresolved,
    }));
    Ok(report)
}

pub(crate) fn human(out: &mut impl Write, report: &Report) -> io::Result<()> {
    let info = report.meta.awards.as_ref().unwrap_or(&Value::Null);
    let rows = report.data.as_array().map(Vec::as_slice);
    let rows = rows.unwrap_or_default();
    writeln!(
        out,
        "Wave {} · award changes for {} · {} unchanged",
        info["wave_number"],
        text(&info["login"]),
        info["unchanged"]
    )?;
    if rows.is_empty() {
        writeln!(out, "No confirmed award changes.")?;
    }
    for row in rows {
        let kind = text(&row["type"]).replace('_', " ");
        let from = points(&row["from"]);
        write!(out, "{}  {kind}  {from} → {}", label(row), row["to"])?;
        links(out, row)?;
    }
    let unresolved = info["unresolved"].as_array().map(Vec::as_slice);
    let unresolved = unresolved.unwrap_or_default();
    if !unresolved.is_empty() {
        writeln!(
            out,
            "Not confirmed in the second report (this does not show lost points):"
        )?;
    }
    for row in unresolved {
        let status = text(&row["status"]).replace('_', " ");
        write!(out, "  {}  {status}", label(row))?;
        if let Some(reason) = row["reason"].as_str() {
            write!(out, " ({})", clean(reason).replace('_', " "))?;
        }
        write!(out, "  last confirmed {}", points(&row["last_confirmed"]))?;
        links(out, row)?;
    }
    Ok(())
}

fn label(row: &Value) -> String {
    format!("{}#{}", text(&row["repo"]), row["number"])
}

fn text(value: &Value) -> String {
    clean(value.as_str().unwrap_or("unknown"))
}

/// Unknown is not zero.
fn points(value: &Value) -> String {
    value
        .as_number()
        .map_or("unknown".to_owned(), Number::to_string)
}

fn links(out: &mut impl Write, row: &Value) -> io::Result<()> {
    for url in [&row["evidence_url"], &row["pr_url"]] {
        if let Some(url) = url.as_str() {
            write!(out, "  {}", clean(url))?;
        }
    }
    writeln!(out)
}
