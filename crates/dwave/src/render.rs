use crate::args::Cli;
use chrono::{DateTime, Local, Offset, TimeDelta, TimeZone, Utc};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    io::{self, IsTerminal, Write},
};
use wave_core::{
    engine::IssueReference,
    filter::{assigned, github_issue_number, has_pr, repo_name},
    gateway::Metrics,
    repos::AVAILABLE_FIELD,
};

pub enum View {
    Fields,
    Setting,
    Presets,
    Plan,
    Issues,
    /// Per-repository counts; `issues` is the size of the whole matching set.
    RepoRollup {
        issues: u64,
    },
    Issue,
    /// `now` places each wave on the timeline (`starts in`, `ends in`, `ended ... ago`).
    Waves {
        now: DateTime<Utc>,
    },
    Repos,
    WatchList,
    WatchRemoved,
    Changes,
    History,
}

#[derive(Default, Serialize)]
pub struct Meta {
    pub program: Option<String>,
    pub as_of: Option<DateTime<Utc>>,
    pub partial: bool,
    pub warnings: Vec<String>,
    #[serde(flatten)]
    pub metrics: Metrics,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Page {
    pub page: u32,
    pub limit: u32,
    pub total: u64,
    /// An unfinished title search reports the number of confirmed matches.
    #[serde(skip_serializing_if = "is_true")]
    pub total_exact: bool,
    /// Total number of pages; 0 when nothing matched.
    pub pages: u64,
    /// The page to request next, or `null` on the last page.
    pub next_page: Option<u32>,
}

fn is_true(value: &bool) -> bool {
    *value
}

impl Page {
    pub fn new(page: u32, limit: u32, total: u64) -> Self {
        let per_page = u64::from(limit.max(1));
        Self {
            page,
            limit,
            total,
            total_exact: true,
            pages: total.div_ceil(per_page),
            next_page: (u64::from(page) * per_page < total)
                .then(|| page.checked_add(1))
                .flatten(),
        }
    }

    /// `Page 2 of 10`, or just `Page 1` when nothing matched.
    fn label(&self) -> String {
        if self.pages == 0 || !self.total_exact {
            format!("Page {}", self.page)
        } else {
            format!("Page {} of {}", self.page, self.pages)
        }
    }

    fn next_hint(&self) -> String {
        self.next_page
            .map(|next| format!(" · next: --page {next}"))
            .unwrap_or_default()
    }
}

pub struct Report {
    view: View,
    pub data: Value,
    pub meta: Meta,
    pub page: Option<Page>,
    pub changed: bool,
    pub failed_check: bool,
}

impl Report {
    pub fn new(view: View, data: Value, as_of: Option<DateTime<Utc>>) -> Self {
        Self {
            view,
            data,
            meta: Meta {
                as_of,
                ..Meta::default()
            },
            page: None,
            changed: false,
            failed_check: false,
        }
    }

    pub fn program(mut self, program: &str) -> Self {
        self.meta.program = Some(program.to_owned());
        self
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum EnvelopeData<'a> {
    Whole(&'a Value),
    Record([&'a Value; 1]),
}

#[derive(Serialize)]
struct Envelope<'a> {
    schema: &'static str,
    meta: &'a Meta,
    data: EnvelopeData<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    page: Option<&'a Page>,
}

pub fn write(report: &Report, cli: &Cli) -> anyhow::Result<()> {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    if cli.json || cli.ndjson {
        let records = report
            .data
            .as_array()
            .filter(|records| cli.ndjson && !records.is_empty());
        if let Some(records) = records {
            for record in records {
                machine(&mut stdout, report, EnvelopeData::Record([record]))?;
            }
        } else {
            machine(&mut stdout, report, EnvelopeData::Whole(&report.data))?;
        }
    } else {
        let color = stdout.is_terminal() && !cli.no_color && std::env::var_os("NO_COLOR").is_none();
        human(&mut stdout, report, color)?;
        if let Some(as_of) = report.meta.as_of {
            writeln!(stderr, "As of {}", as_of.to_rfc3339())?;
        } else {
            writeln!(stderr, "As of unknown")?;
        }
        if report.meta.partial {
            writeln!(stderr, "Partial results")?;
        }
        for warning in &report.meta.warnings {
            writeln!(stderr, "Warning: {}", clean(warning))?;
        }
    }
    if cli.verbose > 0 {
        let metrics = report.meta.metrics;
        writeln!(
            stderr,
            "Requests: {} ({} retries, {} unchanged, {} bytes)",
            metrics.requests, metrics.retries, metrics.not_modified, metrics.bytes
        )?;
    }
    stdout.flush()?;
    Ok(())
}

fn machine(output: &mut impl Write, report: &Report, data: EnvelopeData<'_>) -> anyhow::Result<()> {
    serde_json::to_writer(
        &mut *output,
        &Envelope {
            schema: "dwave/v1",
            meta: &report.meta,
            data,
            page: report.page.as_ref(),
        },
    )?;
    writeln!(output)?;
    Ok(())
}

fn human(out: &mut impl Write, report: &Report, color: bool) -> io::Result<()> {
    let data = &report.data;
    let rows = data.as_array().map(Vec::as_slice).unwrap_or_default();
    match report.view {
        View::Fields => fields(out, data),
        View::Setting => writeln!(out, "{}", cell(&data["value"])),
        View::Presets => {
            let width = name_width(rows.iter().map(|row| &row["name"]), 18);
            heading(
                out,
                color,
                &format!("{:<width$} {:<21} FILTER", "PRESET", "COST"),
            )?;
            for row in rows {
                let mut filters = Vec::new();
                if let Some(parts) = row["filter"].as_object() {
                    for (key, value) in parts {
                        if !value.is_null()
                            && value.as_array().is_none_or(|values| !values.is_empty())
                        {
                            filters.push(format!("{key}={}", cell(value)));
                        }
                    }
                }
                if row["requires_repo"].as_bool() == Some(true) {
                    filters.push("--repo required".into());
                }
                writeln!(
                    out,
                    "{:<width$} {:<21} {}",
                    cell(&row["name"]),
                    cell(&row["estimated_cost"]),
                    filters.join(", ")
                )?;
            }
            Ok(())
        }
        View::Plan => {
            let plan = data.get("plan").unwrap_or(data);
            writeln!(out, "Mode: {}", cell(&plan["mode"]))?;
            writeln!(out, "Remote query: {}", cell(&plan["remote"]))?;
            writeln!(out, "Local filters: {}", cell(&plan["local"]))?;
            writeln!(out, "{}", plan_size(plan))?;
            if let Some(line) = measured(plan) {
                writeln!(out, "{line}")?;
            }
            if let Some(total) = data["total"].as_u64() {
                writeln!(out, "Matching issues: {total}")?;
            }
            if plan["all"].as_bool() == Some(true) {
                writeln!(out, "Whole matching set: yes")?;
            }
            if let Some(cached) = plan["cached"].as_bool() {
                let cache = match plan["fresh"].as_bool() {
                    Some(true) => "fresh",
                    _ if cached => "stale or incomplete",
                    _ => "empty",
                };
                writeln!(out, "Cache: {cache}")?;
            }
            if let Some(next) = plan["next_sync"].as_str() {
                writeln!(out, "Next run: {}", next_run(next, plan))?;
            }
            if let Some(budget) = plan["max_requests"].as_u64() {
                writeln!(out, "Request budget: {budget} per run (--max-requests)")?;
            }
            Ok(())
        }
        View::Issues => {
            let references: Vec<_> = rows
                .iter()
                .map(|row| {
                    let repo = issue_ref(row);
                    let id = cell(&row["id"]);
                    // Keep a full Wave ID when there is no usable GitHub reference.
                    let id = if IssueReference::parse(&repo).is_ok() {
                        fit(&id, 8)
                    } else {
                        id
                    };
                    (repo, id)
                })
                .collect();
            let (repo_width, id_width) =
                references
                    .iter()
                    .fold((32, 8), |(repo_width, id_width), (repo, id)| {
                        (
                            repo_width.max(repo.chars().count()),
                            id_width.max(id.chars().count()),
                        )
                    });
            heading(
                out,
                color,
                &format!(
                    "{:>7} {:>7}  {:<15} {:<3} {:<repo_width$} {:<id_width$} {}",
                    "POINTS", "PENDING", "ASSIGNEE", "PR", "REPO#ISSUE", "ID", "TITLE"
                ),
            )?;
            for (row, (repo, id)) in rows.iter().zip(references) {
                writeln!(
                    out,
                    "{:>7} {:>7}  {:<15} {:<3} {repo:<repo_width$} {id:<id_width$} {}{}",
                    cell(&row["points"]),
                    cell(&row["pendingApplicationsCount"]),
                    fit(&assignee(row), 15),
                    pr_label(row),
                    fit(&cell(&row["title"]), 80),
                    github_label(row),
                )?;
            }
            if let Some(page) = &report.page {
                let qualifier = if page.total_exact {
                    ""
                } else {
                    " confirmed so far"
                };
                writeln!(
                    out,
                    "{} · {} of {} issue(s){qualifier}{}",
                    page.label(),
                    rows.len(),
                    page.total,
                    page.next_hint()
                )?;
            }
            Ok(())
        }
        View::RepoRollup { issues } => {
            // Never truncate: the name is what `issues --repo` takes, so the
            // column widens to the longest one instead.
            let width = rows
                .iter()
                .map(|row| cell(&row["repo"]).chars().count())
                .max()
                .unwrap_or(0)
                .max(40);
            heading(
                out,
                color,
                &format!(
                    "{:<width$} {:>6} {:>7} {:>8}",
                    "REPO", "ISSUES", "POINTS", "WEIGHTED"
                ),
            )?;
            for row in rows {
                writeln!(
                    out,
                    "{:<width$} {:>6} {:>7} {:>8}",
                    cell(&row["repo"]),
                    cell(&row["issues"]),
                    cell(&row["points"]),
                    cell(&row["weighted_points"]),
                )?;
            }
            match &report.page {
                Some(page) if !page.total_exact && issues == 0 => {
                    writeln!(out, "No matching issues confirmed so far")?
                }
                _ if issues == 0 => writeln!(out, "No matching issues")?,
                Some(page) => {
                    let shown = if rows.len() as u64 == page.total {
                        String::new()
                    } else {
                        format!("{} · {} of ", page.label(), rows.len())
                    };
                    let qualifier = if page.total_exact {
                        ""
                    } else {
                        " confirmed so far"
                    };
                    writeln!(
                        out,
                        "{shown}{} repositories · {issues} issues{qualifier}{} · drill in with: dwave issues --repo OWNER/REPO",
                        page.total,
                        page.next_hint()
                    )?;
                }
                None => {}
            }
            Ok(())
        }
        View::Issue => {
            heading(out, color, &cell(&data["title"]))?;
            writeln!(out, "Issue: {}", issue_ref(data))?;
            writeln!(out, "Wave ID: {}", cell(&data["id"]))?;
            writeln!(out, "State: {}", cell(&data["state"]))?;
            writeln!(out, "Points: {}", cell(&data["points"]))?;
            writeln!(
                out,
                "Pending applications: {}",
                cell(&data["pendingApplicationsCount"])
            )?;
            writeln!(out, "Assignee: {}", assignee(data))?;
            writeln!(
                out,
                "Wave PR: {}",
                data.get("prLink")
                    .and_then(Value::as_str)
                    .map_or_else(|| pr_label(data).to_owned(), clean,)
            )?;
            if let (Some(repo), Some(number)) = (repo_name(data), github_issue_number(data)) {
                writeln!(
                    out,
                    "GitHub issue: https://github.com/{}/issues/{number}",
                    clean(repo)
                )?;
            }
            if data.get("github").is_some() {
                writeln!(out, "GitHub status: {}", cell(&data["github"]))?;
                writeln!(out, "GitHub as of: {}", cell(&data["github_as_of"]))?;
            }
            Ok(())
        }
        View::Waves { now } => waves(out, color, rows, now, &Local),
        View::Repos => {
            // Never truncate: the name is what `issues --repo` takes, so the
            // column widens to the longest one instead.
            let width = name_width(
                rows.iter().map(|row| &row["repo"]["gitHubRepoFullName"]),
                40,
            );
            heading(
                out,
                color,
                &format!(
                    "{:<width$} {:>8} {:>9} {:>12} {:>11} {:>5}  {:<28} TAGS",
                    "REPO",
                    "ALL OPEN",
                    "AVAILABLE",
                    "WEIGHTED PTS",
                    "POINTS LEFT",
                    "MULT",
                    "LANGUAGES"
                ),
            )?;
            for row in rows {
                // Null until the available-issue scope is synced.
                let available = &row[AVAILABLE_FIELD];
                writeln!(
                    out,
                    "{:<width$} {:>8} {:>9} {:>12} {:>11} {:>5}  {:<28} {}",
                    cell(&row["repo"]["gitHubRepoFullName"]),
                    cell(&row["issueCount"]),
                    cell(&available["issues"]),
                    cell(&available["weighted_points"]),
                    cell(&row["pointsRemaining"]),
                    multiplier(&row["pointsMultiplier"]),
                    fit(&languages(&row["repo"]["languages"]), 28),
                    fit(&tags(&row["repo"]["tags"]), 40),
                )?;
            }
            match &report.page {
                Some(page) if rows.is_empty() && page.total > 0 => writeln!(
                    out,
                    "No repositories on page {} of {}",
                    page.page, page.pages
                )?,
                _ if rows.is_empty() => writeln!(out, "No matching repositories")?,
                Some(page) => writeln!(
                    out,
                    "{} · {} of {} repositories{} · use one with: dwave issues --repo OWNER/REPO",
                    page.label(),
                    rows.len(),
                    page.total,
                    page.next_hint()
                )?,
                None => {}
            }
            Ok(())
        }
        View::WatchList => {
            heading(
                out,
                color,
                &format!("{:<36} {:<25} NOTE", "ISSUE ID", "ADDED"),
            )?;
            for row in rows {
                writeln!(
                    out,
                    "{:<36} {:<25} {}",
                    cell(&row["issue_id"]),
                    cell(&row["added_at"]),
                    cell(&row["note"])
                )?;
            }
            if rows.is_empty() {
                writeln!(out, "No watched issues")?;
            }
            Ok(())
        }
        View::WatchRemoved => {
            for row in rows {
                let action = if row["removed"].as_bool() == Some(true) {
                    "Removed"
                } else {
                    "Was not watched:"
                };
                writeln!(out, "{action} {}", cell(&row["issue_id"]))?;
            }
            Ok(())
        }
        View::Changes => {
            if rows.is_empty() && !report.meta.partial {
                writeln!(out, "No changes")?;
            }
            for row in rows {
                change(out, row)?;
            }
            Ok(())
        }
        View::History => {
            if rows.is_empty() {
                writeln!(out, "No snapshots")?;
            }
            for row in rows {
                writeln!(
                    out,
                    "{}  {}  {}",
                    cell(&row["taken_at"]),
                    cell(&row["issue_id"]),
                    cell(&row["snapshot"])
                )?;
                if let Some(changes) = row["changes"].as_array() {
                    for row in changes {
                        change(out, row)?;
                    }
                }
            }
            Ok(())
        }
    }
}

fn fields(out: &mut impl Write, data: &Value) -> io::Result<()> {
    if let Some(values) = data.as_object() {
        for (key, value) in values {
            writeln!(out, "{}: {}", clean(key), cell(value))?;
        }
        Ok(())
    } else {
        writeln!(out, "{}", cell(data))
    }
}

fn change(out: &mut impl Write, row: &Value) -> io::Result<()> {
    write!(
        out,
        "{}  {}  {}",
        cell(&row["taken_at"]),
        cell(&row["issue_id"]),
        cell(&row["type"]).replace('_', " ")
    )?;
    if row.get("from").is_some() || row.get("to").is_some() {
        write!(out, "  {} → {}", cell(&row["from"]), cell(&row["to"]))?;
    }
    for key in ["who", "url"] {
        if let Some(value) = row.get(key) {
            write!(out, "  {}", cell(value))?;
        }
    }
    writeln!(out)
}

fn count(number: u64, noun: &str) -> String {
    format!("{number} {noun}{}", if number == 1 { "" } else { "s" })
}

/// How big a plan's scope is: the pages of a full sync, or of an uncached
/// page listing. The next run can cost far less; `next_run` says how much.
fn plan_size(plan: &Value) -> String {
    let pages = plan["estimated_requests"].as_u64();
    if plan["mode"] != "scoped_sync" {
        return match pages {
            Some(pages) => format!("Uncached fetch size: {}", count(pages, "page")),
            None => "Uncached fetch size: unknown (a title search reads pages until it has enough matches)".into(),
        };
    }
    let Some(pages) = pages else {
        return "Full sync size: unknown (not measured; --explain without --offline measures it with 1 probe request)".into();
    };
    let (at_most, source) = match plan["estimate_basis"].as_str() {
        Some("upper_bound") => (
            "at most ",
            Some("bound from a broader scope's cached total"),
        ),
        Some("listing") => ("", Some("from the cached listing total")),
        Some("scope") => ("", Some("from this scope's last probe")),
        _ => ("", None),
    };
    let notes: Vec<_> = plan["estimated_issues"]
        .as_u64()
        .map(|issues| format!("{} in scope", count(issues, "issue")))
        .into_iter()
        .chain(source.map(str::to_owned))
        .collect();
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!(" ({})", notes.join("; "))
    };
    format!("Full sync size: {at_most}{}{notes}", count(pages, "page"))
}

/// The requests an explain itself spent to measure the scope, if any.
fn measured(plan: &Value) -> Option<String> {
    let measured = &plan["measured"];
    let requests = measured["requests"].as_u64().filter(|spent| *spent > 0)?;
    let mut parts = Vec::new();
    if measured["program"].as_bool() == Some(true) {
        parts.push("program record");
    }
    if measured["repo_lookup"]
        .as_u64()
        .is_some_and(|spent| spent > 0)
    {
        parts.push("repository lookup");
    }
    if measured["probe"].as_bool() == Some(true) {
        parts.push("size probe");
    }
    // A failed request is counted too, but leaves nothing to reuse.
    let stored = if parts.is_empty() {
        "nothing stored, see the warnings".to_owned()
    } else {
        format!("stored for the next run: {}", parts.join(" + "))
    };
    Some(format!(
        "Measured with: {} ({stored})",
        count(requests, "request")
    ))
}

/// What the next run fetches and how many requests that takes in all.
fn next_run(next: &str, plan: &Value) -> String {
    let run = &plan["next_run"];
    let bound = run["bound"].as_str();
    let what = match next {
        "none" if plan["fresh"].as_bool() == Some(false) => "offline: only the cache is read",
        "none" => "cache is fresh",
        "pages" => "fetches result pages",
        "resume" => "continues the unfinished sync from its cursor",
        "incremental" => "incremental sync of recently updated issues",
        "full" => "full sync",
        other => return clean(other),
    };
    let mut parts = Vec::new();
    for (key, label) in [
        ("program", "program record"),
        ("repo_lookup", "repository lookup"),
        ("probe", "probe"),
    ] {
        if let Some(spent) = run[key].as_u64().filter(|spent| *spent > 0) {
            parts.push(format!("{spent} {label}"));
        }
    }
    match run["pages"].as_u64() {
        Some(0) => {}
        Some(pages) if bound == Some("at_least") => parts.push(format!("{pages} or more pages")),
        Some(pages) => parts.push(count(pages, "page")),
        None => parts.push("an unmeasured number of pages".into()),
    }
    let amount = match (run["requests"].as_u64(), bound) {
        (Some(requests), Some("exact")) => count(requests, "request"),
        (Some(requests), Some("at_most")) => format!("at most {}", count(requests, "request")),
        (Some(requests), Some("at_least")) => format!("{requests} or more requests"),
        (Some(requests), _) => format!("~{}", count(requests, "request")),
        (None, _) => "unknown".into(),
    };
    let detail = if parts.is_empty() {
        what.to_owned()
    } else {
        format!("{}; {what}", parts.join(" + "))
    };
    let budget = match (plan["suggested_max_requests"].as_u64(), next, bound) {
        (None, ..) => String::new(),
        (Some(enough), "full", Some("at_most")) => {
            format!("; may exceed the request budget, --max-requests {enough} is enough")
        }
        (Some(enough), "full", _) => {
            format!("; exceeds the request budget, rerun with --max-requests {enough}")
        }
        (Some(enough), ..) => format!(
            "; more than the request budget: rerun to continue, or use --max-requests {enough}"
        ),
    };
    format!("{amount} ({detail}){budget}")
}

fn assignee(issue: &Value) -> String {
    fn username(value: &Value) -> Option<&str> {
        value.as_str().or_else(|| {
            [
                "gitHubUsername",
                "githubUsername",
                "username",
                "login",
                "name",
            ]
            .into_iter()
            .find_map(|key| value[key].as_str())
        })
    }
    let assignees: BTreeSet<_> = std::iter::once(&issue["assignedApplicant"])
        .chain(issue["assignees"].as_array().into_iter().flatten())
        .filter_map(username)
        .map(clean)
        .filter(|name| !name.is_empty())
        .collect();
    if assignees.is_empty() {
        match assigned(issue) {
            Some(true) => "assigned".into(),
            Some(false) => "-".into(),
            None => "?".into(),
        }
    } else {
        assignees.into_iter().collect::<Vec<_>>().join(", ")
    }
}

/// Wave reports languages as `{name: bytes}`; show the largest first.
fn languages(value: &Value) -> String {
    let mut names: Vec<(u64, String)> = match value {
        Value::Object(languages) => languages
            .iter()
            .map(|(name, bytes)| (bytes.as_u64().unwrap_or(0), clean(name)))
            .collect(),
        Value::Array(languages) => languages
            .iter()
            .filter_map(Value::as_str)
            .map(|name| (0, clean(name)))
            .collect(),
        _ => Vec::new(),
    };
    if names.is_empty() {
        return "-".into();
    }
    names.sort_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
    names
        .into_iter()
        .map(|(_, name)| name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Wave's per-repository points multiplier, such as `2x`.
fn multiplier(value: &Value) -> String {
    let factor = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    };
    match (factor, value) {
        (Some(factor), _) => format!("{factor}x"),
        (None, Value::Null) => "-".into(),
        (None, other) => cell(other),
    }
}

/// Repository tags arrive as `[{name, ...}]`; show their names.
fn tags(value: &Value) -> String {
    let names: Vec<_> = value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tag| tag.as_str().or_else(|| tag["name"].as_str()))
        .map(clean)
        .filter(|name| !name.trim().is_empty())
        .collect();
    if names.is_empty() {
        "-".into()
    } else {
        names.join(", ")
    }
}

/// The waves table in time zone `tz`. Every date carries its UTC offset, and
/// `WHEN` says where `now` falls, so a start date cannot be misread as UTC.
fn waves<Tz: TimeZone>(
    out: &mut impl Write,
    color: bool,
    rows: &[Value],
    now: DateTime<Utc>,
    tz: &Tz,
) -> io::Result<()>
where
    Tz::Offset: std::fmt::Display,
{
    heading(
        out,
        color,
        &format!(
            "{:<7} {:<14} {:>12}  {:<27}  {:<27}  WHEN",
            "WAVE", "STATUS", "BUDGET", "START", "END"
        ),
    )?;
    for row in rows {
        let start = wave_time(&row["startDate"]);
        let end = wave_time(&row["endDate"]);
        writeln!(
            out,
            "{:<7} {:<14} {:>12}  {:<27}  {:<27}  {}",
            cell(&row["waveNumber"]),
            cell(&row["status"]),
            usd(&row["budgetUSD"]),
            start.map_or_else(|| cell(&row["startDate"]), |time| local_time(time, tz)),
            end.map_or_else(|| cell(&row["endDate"]), |time| local_time(time, tz)),
            wave_when(start, end, now)
        )?;
    }
    if rows.is_empty() {
        writeln!(out, "No matching waves")?;
    } else {
        writeln!(
            out,
            "Times are local (UTC{} now); --json and --ndjson keep Wave's UTC timestamps",
            tz.offset_from_utc_datetime(&now.naive_utc()).fix()
        )?;
    }
    Ok(())
}

fn wave_time(value: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

/// `2026-12-16 Wed 22:00 +08:00`: the weekday and offset make the day unambiguous.
fn local_time<Tz: TimeZone>(time: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    time.with_timezone(tz)
        .format("%Y-%m-%d %a %H:%M %:z")
        .to_string()
}

/// Where `now` falls relative to a wave: `starts in 5d 22h`, `ends in 3d 4h`,
/// `ended 12d 1h ago`; `-` when neither date is known.
fn wave_when(
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> String {
    match (start, end) {
        (Some(start), _) if now < start => format!("starts in {}", span(start - now)),
        (_, Some(end)) if now >= end => format!("ended {} ago", span(now - end)),
        (_, Some(end)) => format!("ends in {}", span(end - now)),
        (Some(start), None) => format!("started {} ago", span(now - start)),
        (None, None) => "-".into(),
    }
}

/// Whole units, rounded down: `5d 22h`, `3h 7m`, `42m`, or `<1m`.
fn span(delta: TimeDelta) -> String {
    let minutes = delta.num_minutes();
    let (days, hours, minutes) = (minutes / 1440, minutes % 1440 / 60, minutes % 60);
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m")
    } else {
        "<1m".into()
    }
}

/// Wave sends budgets as decimal strings such as `"75000.00"`; show `$75,000`.
fn usd(value: &Value) -> String {
    let raw = match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        Value::Null => return "-".into(),
        other => return cell(other),
    };
    let (sign, digits) = raw
        .strip_prefix('-')
        .map_or(("", raw.as_str()), |digits| ("-", digits));
    let (whole, cents) = digits.split_once('.').unwrap_or((digits, ""));
    if whole.is_empty()
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || !cents.bytes().all(|byte| byte.is_ascii_digit())
    {
        return cell(value);
    }
    let mut grouped = String::new();
    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    if cents.bytes().all(|byte| byte == b'0') {
        format!("{sign}${grouped}")
    } else {
        format!("{sign}${grouped}.{cents:0<2}")
    }
}

fn pr_label(issue: &Value) -> &'static str {
    match has_pr(issue) {
        Some(true) => "yes",
        Some(false) => "no",
        None => "?",
    }
}

fn issue_ref(issue: &Value) -> String {
    match (repo_name(issue), github_issue_number(issue)) {
        (Some(repo), Some(number)) => format!("{}#{number}", clean(repo)),
        _ => "-".into(),
    }
}

fn github_label(issue: &Value) -> String {
    match issue.get("github") {
        Some(Value::Null) => " [GitHub unavailable]".into(),
        Some(status) => format!(
            " [GitHub: {}, {} assignee(s), {} PR(s)]",
            cell(&status["state"]),
            status["assignees"].as_array().map_or(0, Vec::len),
            status["linked_prs"].as_array().map_or(0, Vec::len),
        ),
        None => String::new(),
    }
}

pub fn clean(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn cell(value: &Value) -> String {
    match value {
        Value::String(text) => clean(text),
        Value::Null => "-".to_owned(),
        other => clean(&other.to_string()),
    }
}

/// The width of a name column that fits its longest cell.
fn name_width<'a>(names: impl Iterator<Item = &'a Value>, min: usize) -> usize {
    names
        .map(|name| cell(name).chars().count())
        .max()
        .unwrap_or(0)
        .max(min)
}

fn fit(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max.saturating_sub(1)).collect();
    match (chars.next(), chars.next()) {
        (Some(last), None) => format!("{prefix}{last}"),
        (Some(_), Some(_)) => format!("{prefix}…"),
        _ => prefix,
    }
}

fn heading(out: &mut impl Write, color: bool, text: &str) -> io::Result<()> {
    if color {
        writeln!(out, "\x1b[1m{text}\x1b[0m")
    } else {
        writeln!(out, "{text}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;
    use serde_json::json;

    #[test]
    fn issue_table_keeps_long_repository_references_copyable() {
        let long_repo = "organization-with-a-long-name/repository-with-a-long-name";
        let report = Report::new(
            View::Issues,
            json!([
                {
                    "id": "7c4bb135-e268-4f05-8c7b-a295195ae2db",
                    "repo": { "gitHubRepoFullName": long_repo },
                    "gitHubIssueNumber": 123,
                    "title": "Long reference"
                },
                {
                    "id": "239d4125-a5fe-420c-8261-25d673bfd18c",
                    "repo": { "gitHubRepoFullName": "owner/repo" },
                    "gitHubIssueNumber": 4,
                    "title": "Short reference"
                }
            ]),
            None,
        );
        let mut out = Vec::new();
        human(&mut out, &report, false).unwrap();
        let output = String::from_utf8(out).unwrap();
        let lines: Vec<_> = output.lines().collect();

        for (line, repo, number, title) in [
            (lines[1], long_repo, 123, "Long reference"),
            (lines[2], "owner/repo", 4, "Short reference"),
        ] {
            let printed_ref = line.split_whitespace().nth(4).unwrap();
            assert_eq!(
                IssueReference::parse(printed_ref).unwrap(),
                IssueReference::GitHub(repo.into(), number)
            );
            let title_column = line.split_once(title).unwrap().0.chars().count();
            assert_eq!(Some(title_column), lines[0].find("TITLE"));
        }
        assert_eq!(lines[2].split_whitespace().nth(5), Some("239d412…"));
    }

    #[test]
    fn repo_table_widens_for_long_names_and_keeps_every_column_aligned() {
        let long_repo = "organization-with-a-long-name/repository-with-a-long-name";
        assert!(long_repo.len() > 40);
        let report = Report::new(
            View::Repos,
            json!([
                {
                    "issueCount": 301,
                    "pointsRemaining": 24400,
                    "pointsMultiplier": 2,
                    "repo": { "gitHubRepoFullName": long_repo, "languages": { "Rust": 1 } },
                    "dwave_available": { "issues": 18, "weighted_points": 3600 },
                },
                {
                    "issueCount": 7,
                    "pointsRemaining": 950,
                    "repo": { "gitHubRepoFullName": "owner/repo", "languages": { "Go": 1 } },
                    "dwave_available": null,
                },
            ]),
            None,
        );
        let mut out = Vec::new();
        human(&mut out, &report, false).unwrap();
        let output = String::from_utf8(out).unwrap();
        let lines: Vec<_> = output.lines().collect();
        let end_of =
            |line: &str, text: &str| line.find(text).map(|start| start + text.chars().count());

        // The name is never cut, so it can be pasted into `issues --repo`.
        assert!(lines[1].starts_with(&format!("{long_repo} ")), "{output}");
        for (line, cells, language) in [
            (lines[1], ["301", "18", "3600", "24400", "2x"], "Rust"),
            (lines[2], ["7", "-", "-", "950", "-"], "Go"),
        ] {
            assert_eq!(
                line.split_whitespace().skip(1).take(5).collect::<Vec<_>>(),
                cells
            );
            // Numbers end under their right-aligned headers.
            let headers = [
                " ALL OPEN ",
                " AVAILABLE ",
                " WEIGHTED PTS ",
                " POINTS LEFT ",
                " MULT ",
            ];
            let mut from = long_repo.len();
            for (header, value) in headers.into_iter().zip(cells) {
                let value = format!(" {value} ");
                let end = from + end_of(&line[from..], &value).unwrap();
                assert_eq!(Some(end), end_of(lines[0], header), "{header}\n{output}");
                from = end - 1;
            }
            assert_eq!(line.find(language), lines[0].find("LANGUAGES"), "{output}");
        }
    }

    #[test]
    fn preset_table_widens_for_long_preset_names() {
        let long_name = "a-preset-name-longer-than-eighteen";
        let report = Report::new(
            View::Presets,
            json!([
                { "name": long_name, "estimated_cost": "scoped", "filter": { "state": "open" } },
                { "name": "repo", "estimated_cost": "repository-dependent", "filter": {} },
            ]),
            None,
        );
        let mut out = Vec::new();
        human(&mut out, &report, false).unwrap();
        let output = String::from_utf8(out).unwrap();
        let lines: Vec<_> = output.lines().collect();
        assert!(lines[1].starts_with(&format!("{long_name} ")), "{output}");
        assert_eq!(lines[1].find("scoped"), lines[0].find("COST"), "{output}");
        assert_eq!(
            lines[2].find("repository-dependent"),
            lines[0].find("COST"),
            "{output}"
        );
        assert_eq!(
            lines[1].find("state=open"),
            lines[0].find("FILTER"),
            "{output}"
        );
    }

    #[test]
    fn issue_table_keeps_wave_ids_copyable_without_a_github_reference() {
        let id = "7c4bb135-e268-4f05-8c7b-a295195ae2db";
        let report = Report::new(
            View::Issues,
            json!([
                { "id": id, "title": "Sparse record" },
                {
                    "id": id,
                    "repo": { "gitHubRepoFullName": "owner/repo" },
                    "gitHubIssueNumber": 0,
                    "title": "Missing issue number"
                }
            ]),
            None,
        );
        let mut out = Vec::new();
        human(&mut out, &report, false).unwrap();
        let output = String::from_utf8(out).unwrap();
        let lines: Vec<_> = output.lines().collect();

        for (line, title) in [
            (lines[1], "Sparse record"),
            (lines[2], "Missing issue number"),
        ] {
            let printed_id = line.split_whitespace().nth(5).unwrap();
            assert_eq!(
                IssueReference::parse(printed_id).unwrap(),
                IssueReference::Id(id.into())
            );
            assert_eq!(line.find(title), lines[0].find("TITLE"));
        }
    }

    #[test]
    fn page_counts_pages_and_points_to_the_next_one() {
        let middle = Page::new(2, 100, 930);
        assert_eq!((middle.pages, middle.next_page), (10, Some(3)));
        let last = Page::new(10, 100, 930);
        assert_eq!((last.pages, last.next_page), (10, None));
        let exact = Page::new(2, 10, 20);
        assert_eq!((exact.pages, exact.next_page), (2, None));
        let before_exact_end = Page::new(1, 10, 20);
        assert_eq!(before_exact_end.next_page, Some(2));
        let empty = Page::new(1, 20, 0);
        assert_eq!((empty.pages, empty.next_page), (0, None));
        let beyond = Page::new(12, 100, 930);
        assert_eq!((beyond.pages, beyond.next_page), (10, None));
        assert_eq!(Page::new(u32::MAX, 1, u64::MAX).next_page, None);
    }

    #[test]
    fn page_serializes_a_null_next_page() {
        assert_eq!(
            serde_json::to_value(Page::new(1, 20, 7)).unwrap(),
            json!({ "page": 1, "limit": 20, "total": 7, "pages": 1, "next_page": null })
        );
    }

    #[test]
    fn page_labels_and_next_hints() {
        assert_eq!(Page::new(2, 100, 930).label(), "Page 2 of 10");
        assert_eq!(Page::new(2, 100, 930).next_hint(), " · next: --page 3");
        assert_eq!(Page::new(10, 100, 930).next_hint(), "");
        assert_eq!(Page::new(1, 20, 0).label(), "Page 1");
    }

    #[test]
    fn plan_keeps_the_full_sync_size_apart_from_the_next_run_cost() {
        // A fresh cache: the scope is 25 pages, the next run costs nothing.
        let fresh = json!({
            "mode": "scoped_sync", "estimated_requests": 25, "estimated_issues": 2412,
            "estimate_basis": "scope", "fresh": true, "max_requests": 50,
            "next_run": { "requests": 0, "bound": "exact", "program": 0, "repo_lookup": 0, "probe": 0, "pages": 0 },
        });
        assert_eq!(
            plan_size(&fresh),
            "Full sync size: 25 pages (2412 issues in scope; from this scope's last probe)"
        );
        assert_eq!(next_run("none", &fresh), "0 requests (cache is fresh)");
        assert_eq!(measured(&fresh), None);

        let mut stale_program = fresh.clone();
        stale_program["next_run"] = json!({ "requests": 1, "bound": "exact", "program": 1, "repo_lookup": 0, "probe": 0, "pages": 0 });
        assert_eq!(
            next_run("none", &stale_program),
            "1 request (1 program record; cache is fresh)"
        );
        let mut offline = fresh.clone();
        offline["fresh"] = json!(false);
        assert_eq!(
            next_run("none", &offline),
            "0 requests (offline: only the cache is read)"
        );
    }

    #[test]
    fn plan_says_what_an_explain_measured_and_what_the_run_then_needs() {
        let measured_plan = json!({
            "mode": "scoped_sync", "estimated_requests": 81, "estimated_issues": 8063,
            "estimate_basis": "probe", "fresh": false, "max_requests": 50,
            "measured": { "requests": 2, "program": true, "repo_lookup": 0, "probe": true },
            "next_run": { "requests": 81, "bound": "about", "program": 0, "repo_lookup": 0, "probe": 0, "pages": 81 },
            "suggested_max_requests": 90,
        });
        assert_eq!(
            plan_size(&measured_plan),
            "Full sync size: 81 pages (8063 issues in scope)"
        );
        assert_eq!(
            measured(&measured_plan).as_deref(),
            Some(
                "Measured with: 2 requests (stored for the next run: program record + size probe)"
            )
        );
        assert_eq!(
            next_run("full", &measured_plan),
            "~81 requests (81 pages; full sync); exceeds the request budget, rerun with --max-requests 90"
        );

        // One probe request, and a sync that fits the budget.
        let small = json!({
            "mode": "scoped_sync", "estimated_requests": 1, "estimated_issues": 7,
            "estimate_basis": "listing",
            "measured": { "requests": 1, "program": false, "repo_lookup": 0, "probe": true },
            "next_run": { "requests": 3, "bound": "about", "program": 1, "repo_lookup": 0, "probe": 1, "pages": 1 },
        });
        assert_eq!(
            plan_size(&small),
            "Full sync size: 1 page (7 issues in scope; from the cached listing total)"
        );
        assert_eq!(
            measured(&small).as_deref(),
            Some("Measured with: 1 request (stored for the next run: size probe)")
        );
        // A probe that failed was still spent, but there is nothing to reuse.
        let failed = json!({
            "measured": { "requests": 1, "program": false, "repo_lookup": 0, "probe": false },
        });
        assert_eq!(
            measured(&failed).as_deref(),
            Some("Measured with: 1 request (nothing stored, see the warnings)")
        );
        assert_eq!(
            next_run("full", &small),
            "~3 requests (1 program record + 1 probe + 1 page; full sync)"
        );
    }

    #[test]
    fn plan_labels_bounds_and_unknown_sizes_honestly() {
        let bounded = json!({
            "mode": "scoped_sync", "estimated_requests": 81, "estimated_issues": 8063,
            "estimate_basis": "upper_bound",
            "next_run": { "requests": 82, "bound": "at_most", "program": 0, "repo_lookup": 0, "probe": 1, "pages": 81 },
            "suggested_max_requests": 90,
        });
        assert_eq!(
            plan_size(&bounded),
            "Full sync size: at most 81 pages (8063 issues in scope; bound from a broader scope's cached total)"
        );
        assert_eq!(
            next_run("full", &bounded),
            "at most 82 requests (1 probe + 81 pages; full sync); may exceed the request budget, --max-requests 90 is enough"
        );

        let unknown = json!({
            "mode": "scoped_sync", "estimated_requests": null,
            "next_run": { "requests": null, "bound": "unknown", "program": 1, "repo_lookup": 0, "probe": 1, "pages": null },
        });
        assert_eq!(
            plan_size(&unknown),
            "Full sync size: unknown (not measured; --explain without --offline measures it with 1 probe request)"
        );
        assert_eq!(
            next_run("full", &unknown),
            "unknown (1 program record + 1 probe + an unmeasured number of pages; full sync)"
        );

        let incremental = json!({
            "mode": "scoped_sync", "estimated_requests": 25,
            "next_run": { "requests": 1, "bound": "at_least", "program": 0, "repo_lookup": 0, "probe": 0, "pages": 1 },
        });
        assert_eq!(
            next_run("incremental", &incremental),
            "1 or more requests (1 or more pages; incremental sync of recently updated issues)"
        );
        let resume = json!({
            "mode": "scoped_sync", "estimated_requests": 81,
            "next_run": { "requests": 60, "bound": "about", "program": 0, "repo_lookup": 0, "probe": 0, "pages": 60 },
            "suggested_max_requests": 70,
        });
        assert_eq!(
            next_run("resume", &resume),
            "~60 requests (60 pages; continues the unfinished sync from its cursor); more than the request budget: rerun to continue, or use --max-requests 70"
        );

        let passthrough = json!({
            "mode": "passthrough", "estimated_requests": 1,
            "next_run": { "requests": 1, "bound": "about", "program": 0, "repo_lookup": 0, "probe": 0, "pages": 1 },
        });
        assert_eq!(plan_size(&passthrough), "Uncached fetch size: 1 page");
        assert_eq!(
            next_run("pages", &passthrough),
            "~1 request (1 page; fetches result pages)"
        );
    }

    #[test]
    fn multiplier_cells() {
        assert_eq!(multiplier(&json!(2)), "2x");
        assert_eq!(multiplier(&json!(1.5)), "1.5x");
        assert_eq!(multiplier(&json!("3")), "3x");
        assert_eq!(multiplier(&Value::Null), "-");
        assert_eq!(multiplier(&json!({})["pointsMultiplier"]), "-");
    }

    #[test]
    fn tag_cells() {
        let tagged = json!([
            { "id": "1", "name": "Build On Stellar Hackathon - IBW 2026", "color": "#fff" },
            { "id": "2", "name": "DeFi\n" },
            { "id": "3", "name": "" },
        ]);
        assert_eq!(
            tags(&tagged),
            "Build On Stellar Hackathon - IBW 2026, DeFi "
        );
        assert_eq!(tags(&json!(["plain"])), "plain");
        assert_eq!(tags(&json!([])), "-");
        assert_eq!(tags(&Value::Null), "-");
    }

    fn utc(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    #[test]
    fn wave_dates_show_the_local_calendar_day_with_its_offset() {
        let pacific = FixedOffset::west_opt(8 * 3600).unwrap();
        let kiribati = FixedOffset::east_opt(14 * 3600).unwrap();
        // Dec 16 in UTC is still Dec 15 west of Greenwich...
        let time = utc("2026-12-16T02:00:35.145Z");
        assert_eq!(local_time(time, &pacific), "2026-12-15 Tue 18:00 -08:00");
        assert_eq!(local_time(time, &Utc), "2026-12-16 Wed 02:00 +00:00");
        // ...and Dec 15 in UTC is already Dec 16 far east of it.
        let time = utc("2026-12-15T12:00:00Z");
        assert_eq!(local_time(time, &kiribati), "2026-12-16 Wed 02:00 +14:00");
        let half_hour = FixedOffset::east_opt(5 * 3600 + 1800).unwrap();
        assert_eq!(local_time(time, &half_hour), "2026-12-15 Tue 17:30 +05:30");
    }

    #[test]
    fn wave_countdown_places_now_on_the_timeline() {
        let start = Some(utc("2026-12-16T14:00:00Z"));
        let end = Some(utc("2026-12-30T14:00:00Z"));
        let when = |now: &str| wave_when(start, end, utc(now));
        assert_eq!(when("2026-12-10T16:00:00Z"), "starts in 5d 22h");
        assert_eq!(when("2026-12-16T13:00:00Z"), "starts in 1h 0m");
        assert_eq!(when("2026-12-16T13:59:00Z"), "starts in 1m");
        assert_eq!(when("2026-12-16T13:59:30Z"), "starts in <1m");
        assert_eq!(when("2026-12-16T14:00:00Z"), "ends in 14d 0h");
        assert_eq!(when("2026-12-27T09:53:00Z"), "ends in 3d 4h");
        assert_eq!(when("2026-12-30T13:17:00Z"), "ends in 43m");
        assert_eq!(when("2026-12-30T14:00:00Z"), "ended <1m ago");
        assert_eq!(when("2027-01-11T15:30:00Z"), "ended 12d 1h ago");
        let now = utc("2026-12-20T00:00:00Z");
        assert_eq!(wave_when(start, None, now), "started 3d 10h ago");
        assert_eq!(wave_when(None, end, now), "ends in 10d 14h");
        assert_eq!(wave_when(None, None, now), "-");
    }

    #[test]
    fn wave_table_shows_local_times_countdowns_and_raw_unparseable_dates() {
        let rows = [
            json!({ "waveNumber": 11, "status": "closed", "budgetUSD": "50000.00",
                    "startDate": "2026-11-18T14:00:35.145Z", "endDate": "2026-12-02T14:00:00.000Z" }),
            json!({ "waveNumber": 12, "status": "upcoming", "budgetUSD": "75000.00",
                    "startDate": "2026-12-16T02:00:00.000Z", "endDate": "2026-12-30T02:00:00.000Z" }),
            json!({ "waveNumber": 13, "status": null, "budgetUSD": null,
                    "startDate": "soon", "endDate": null }),
        ];
        let pacific = FixedOffset::west_opt(8 * 3600).unwrap();
        let mut out = Vec::new();
        waves(
            &mut out,
            false,
            &rows,
            utc("2026-12-10T16:00:00Z"),
            &pacific,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 5, "{text}");
        assert!(
            lines[0].starts_with("WAVE    STATUS               BUDGET  START "),
            "{text}"
        );
        assert!(lines[0].ends_with(" WHEN"), "{text}");
        assert_eq!(lines[1].split_whitespace().nth(2), Some("$50,000"));
        assert!(
            lines[1].contains(
                "2026-11-18 Wed 06:00 -08:00  2026-12-02 Wed 06:00 -08:00  ended 8d 2h ago"
            ),
            "{text}"
        );
        assert!(
            lines[2].contains(
                "2026-12-15 Tue 18:00 -08:00  2026-12-29 Tue 18:00 -08:00  starts in 5d 10h"
            ),
            "{text}"
        );
        assert!(lines[3].contains("soon"), "{text}");
        assert!(lines[3].ends_with(" -"), "{text}");
        assert_eq!(
            lines[4],
            "Times are local (UTC-08:00 now); --json and --ndjson keep Wave's UTC timestamps"
        );

        let mut out = Vec::new();
        waves(&mut out, false, &[], utc("2026-12-10T16:00:00Z"), &Utc).unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .ends_with("No matching waves\n"));
    }

    #[test]
    fn budget_cells() {
        assert_eq!(usd(&json!("75000.00")), "$75,000");
        assert_eq!(usd(&json!("1234567.5")), "$1,234,567.50");
        assert_eq!(usd(&json!("999.99")), "$999.99");
        assert_eq!(usd(&json!("100")), "$100");
        assert_eq!(usd(&json!(250000)), "$250,000");
        assert_eq!(usd(&json!("-1000.00")), "-$1,000");
        assert_eq!(usd(&Value::Null), "-");
        assert_eq!(usd(&json!("n/a")), "n/a");
    }
}
