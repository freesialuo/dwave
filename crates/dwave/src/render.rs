use crate::{args::Cli, wave_time};
use chrono::{DateTime, Local, Offset, TimeDelta, TimeZone, Utc};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, IsTerminal, Write},
};
use wave_core::{
    applications::ApplicantWave,
    drift::Drift,
    engine::IssueReference,
    filter::{assigned, github_issue_number, has_pr, repo_name, wave_completed, WAVE_HAS_PR_FIELD},
    gateway::Metrics,
    github::{GhIssueStatus, GhPr, CLOSING_PRS, COMMENTS, TIMELINE_EVENTS},
    health::{HealthCheck, HEALTH_FIELD},
    repos::AVAILABLE_FIELD,
    rollup::weighted_points,
    store::Store,
};

pub enum View {
    Fields,
    Setting,
    Presets,
    Plan {
        paged_verify: bool,
    },
    Issues {
        weighted: bool,
    },
    /// Per-repository counts; `issues` is the size of the whole matching set.
    RepoRollup {
        issues: u64,
    },
    Issue {
        body: bool,
    },
    /// `now` places each wave on the timeline (`starts in`, `ends in`, `ended ... ago`).
    Waves {
        now: DateTime<Utc>,
    },
    Repos,
    /// Repositories with GitHub merge health; `now` dates the last merge.
    ReposHealth {
        now: DateTime<Utc>,
    },
    WatchList,
    WatchRemoved,
    Changes,
    History,
    /// `dwave applied`: one row per application.
    Applied,
    ApplicationChanges,
    ApplicationTimeline,
    ApplicationSummary,
    Activity,
    Inspect,
    Triage,
    Reconcile,
    Awards,
}

#[derive(Default, Serialize)]
pub struct Meta {
    pub program: Option<String>,
    pub as_of: Option<DateTime<Utc>>,
    pub partial: bool,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applicants_wave: Option<ApplicantWave>,
    /// What `issues --github` found, when it checked anything.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub github_check: Option<GitHubCheck>,
    /// `dwave applied`: counts against the Drips limits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applications: Option<Value>,
    /// `awards diff`: the compared scope and issues it could not settle.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub awards: Option<Value>,
    /// `issues --exclude-applied`: what was left out as applied to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_check: Option<Value>,
    /// What `repos --health` looked up, when it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health_check: Option<HealthCheck>,
    #[serde(flatten)]
    pub metrics: Metrics,
}

/// The outcome of checking a listing's issues against GitHub.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GitHubCheck {
    /// Applied an availability or applicant filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applicants: Option<ApplicantCheck>,
    /// Missing or incomplete annotations when no upper bound was requested.
    #[serde(skip_serializing_if = "is_zero")]
    pub incomplete_wave_histories: u64,
    /// GitHub decided which issues stayed in the result.
    pub filtered: bool,
    /// Which issues were handed to the check.
    pub scope: CheckScope,
    /// How many issues that is.
    pub issues: u64,
    /// Issues whose GitHub status is known.
    pub verified: u64,
    /// Verified issues GitHub shows as taken.
    pub taken: u64,
    pub taken_by: TakenCounts,
    /// Confirmed exclusions due to availability or the applicant bound.
    pub removed: u64,
    /// Issues GitHub definitively has no record of: deleted, really a pull
    /// request, in a repository that is gone or out of reach, or without a
    /// usable GitHub reference on Wave. Left out when `filtered`, and never
    /// a reason to call the result partial: asking again changes nothing.
    pub missing: u64,
    /// Issues whose GitHub status could not be read this time, or that the
    /// request budget did not reach. Left out when `filtered`, so that
    /// every issue listed is confirmed available; a new one waits for the
    /// next run. Each issue handed to the check is exactly one of
    /// `verified`, `missing`, `unverified`, and `unchecked`.
    pub unverified: u64,
    /// Matching issues that were not checked because the requested page was
    /// already full; they belong to later pages.
    pub unchecked: u64,
    /// Checked issues where GitHub disagrees with Wave (each row's
    /// `github_drift`), including taken issues that were left out.
    pub drift: u64,
    pub drift_by: DriftCounts,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ApplicantCheck {
    pub max: u64,
    pub requires_available: bool,
    pub over_limit: u64,
    pub unknown: u64,
}

/// Issues where GitHub disagrees with Wave, by reason; an issue counts
/// under every reason that applies.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DriftCounts {
    pub assignee: u64,
    pub pr: u64,
    pub closed: u64,
    pub applications: u64,
}

impl GitHubCheck {
    /// Counts one checked issue's disagreements with Wave.
    pub fn count_drift(&mut self, reasons: &[Drift]) {
        if reasons.is_empty() {
            return;
        }
        self.drift += 1;
        for reason in reasons {
            *match reason {
                Drift::Assignee => &mut self.drift_by.assignee,
                Drift::Pr => &mut self.drift_by.pr,
                Drift::Closed => &mut self.drift_by.closed,
                Drift::Applications => &mut self.drift_by.applications,
            } += 1;
        }
    }
}

/// The issues a GitHub check looked at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckScope {
    /// The rows of the listing, which the check only annotates.
    #[default]
    Listed,
    /// Every issue matching the filter in Wave.
    Matching,
    /// The issues `--new-since-last` found.
    New,
}

/// Taken issues by reason; an issue counts once, under the first that applies.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TakenCounts {
    pub closed: u64,
    pub assignee: u64,
    pub closing_pr: u64,
    pub referencing_pr: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Page {
    pub page: u32,
    pub limit: u32,
    pub total: u64,
    /// False for a partial count or one that includes unchecked candidates.
    #[serde(skip_serializing_if = "is_true")]
    pub total_exact: bool,
    /// Total number of pages; 0 when nothing matched.
    pub pages: u64,
    /// The page to request next, or `null` on the last page.
    pub next_page: Option<u32>,
    /// What `total` counts while it is not exact.
    #[serde(skip)]
    pub counted: Counted,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn is_true(value: &bool) -> bool {
    *value
}

/// What an inexact [`Page::total`] is, so that the output can call it that.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Counted {
    /// The matches confirmed so far; there may be more.
    #[default]
    Confirmed,
    /// Includes queue positions outside the page this run verified.
    Candidates,
    /// The total Wave reported before the requested page was filled.
    Wave,
    /// The count of a listing that was read only in part.
    Unfinished,
}

impl Counted {
    /// What follows the noun of an inexact total: `4 issue(s) confirmed so far`.
    fn qualifier(self) -> &'static str {
        match self {
            Self::Confirmed => " confirmed so far",
            Self::Candidates => " across queue pages",
            Self::Wave => " (Wave total, listing incomplete)",
            Self::Unfinished => " (listing incomplete)",
        }
    }
}

impl Page {
    pub fn new(page: u32, limit: u32, total: u64) -> Self {
        let per_page = u64::from(limit.max(1));
        Self {
            page,
            limit,
            total,
            total_exact: true,
            counted: Counted::default(),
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
    watch_references: BTreeMap<String, String>,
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
            watch_references: BTreeMap::new(),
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

    /// Resolve each ID once for human output, including repeated log entries.
    pub fn load_watch_references(&mut self, store: &Store) -> anyhow::Result<()> {
        let ids: BTreeSet<_> = self
            .data
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["issue_id"].as_str())
            .collect();
        for id in ids {
            if let Some((repo, number)) = store.cached_github_reference(id)? {
                self.watch_references
                    .insert(id.to_owned(), format!("{}#{number}", clean(&repo)));
            }
        }
        Ok(())
    }

    fn watch_label(&self, row: &Value) -> String {
        let id = cell(&row["issue_id"]);
        match self.watch_references.get(&id) {
            Some(reference) => format!("{reference} ({id})"),
            None => id,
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
    if let Some(wave) = report.meta.applicants_wave {
        writeln!(
            out,
            "Visible GitHub applicants in wave {} · {} to {} (exclusive)",
            wave.number, wave.since, wave.until
        )?;
    }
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
        View::Plan { paged_verify } => {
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
            if let Some(line) = github_cost(plan) {
                writeln!(out, "GitHub check: {line}")?;
                if paged_verify {
                    writeln!(out, "The estimate covers all matches. A page can stop after one extra confirmed issue.")?;
                }
            }
            if let Some(line) = applied_cost(plan) {
                writeln!(out, "Applied check: {line}")?;
            }
            if let Some(budget) = plan["max_requests"].as_u64() {
                writeln!(out, "Request budget: {budget} per run (--max-requests)")?;
            }
            Ok(())
        }
        View::Issues { weighted } => {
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
                    "{}{:>7} {:>7}  {:<15} {:<3} {:<repo_width$} {:<id_width$} {}",
                    if weighted { "WEIGHTED " } else { "" },
                    "POINTS",
                    "PENDING",
                    "ASSIGNEE",
                    "PR",
                    "REPO#ISSUE",
                    "ID",
                    "TITLE"
                ),
            )?;
            for (row, (repo, id)) in rows.iter().zip(references) {
                if weighted {
                    write!(out, "{:>8} ", cell(&row["dwave_weighted_points"]))?;
                }
                writeln!(
                    out,
                    "{:>7} {:>7}  {:<15} {:<3} {repo:<repo_width$} {id:<id_width$} {}{}",
                    cell(&row["points"]),
                    cell(&row["pendingApplicationsCount"]),
                    fit(&assignee(row), 15),
                    pr_label(row),
                    fit(&cell(&row["title"]), 80),
                    github_label(row, report.meta.applicants_wave.is_none()),
                )?;
                classification(out, row)?;
                if report.meta.applicants_wave.is_some()
                    || report
                        .meta
                        .github_check
                        .as_ref()
                        .is_some_and(|check| check.applicants.is_some())
                {
                    let key = if report.meta.applicants_wave.is_some() {
                        "wave_applications"
                    } else {
                        "applications"
                    };
                    let history = &row["github"][key];
                    if history.is_null() {
                        writeln!(out, "  Visible applicants: unknown")?;
                        continue;
                    }
                    writeln!(
                        out,
                        "  Visible applicants: {}{} · first {} · latest {}",
                        cell(&history["count"]),
                        if history["truncated"] == true {
                            " (incomplete history)"
                        } else {
                            ""
                        },
                        cell(&history["first_at"]),
                        cell(&history["latest_at"])
                    )?;
                }
            }
            if let Some(page) = &report.page {
                let (kind, qualifier) = match (page.total_exact, page.counted) {
                    (true, _) => ("", ""),
                    (false, Counted::Candidates) => ("candidate ", page.counted.qualifier()),
                    (false, counted) => ("", counted.qualifier()),
                };
                writeln!(
                    out,
                    "{} · {} of {} {kind}issue(s){qualifier}{}",
                    page.label(),
                    rows.len(),
                    page.total,
                    page.next_hint()
                )?;
            }
            github_footer(out, report)?;
            applied_footer(out, report)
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
                    writeln!(out, "No matching issues{}", page.counted.qualifier())?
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
                        page.counted.qualifier()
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
            github_footer(out, report)?;
            applied_footer(out, report)
        }
        View::Issue { body } => {
            heading(out, color, &cell(&data["title"]))?;
            writeln!(out, "Issue: {}", issue_ref(data))?;
            writeln!(out, "Wave ID: {}", cell(&data["id"]))?;
            writeln!(out, "State: {}", cell(&data["state"]))?;
            writeln!(out, "Points: {}", cell(&data["points"]))?;
            if let Some(score) = weighted_points(data) {
                let factor = &data["pointsMultiplier"];
                if factor.is_number() {
                    writeln!(out, "Weighted points: {score} ({})", multiplier(factor))?;
                } else {
                    writeln!(out, "Weighted points: {score}")?;
                }
            }
            writeln!(out, "Labels: {}", tags(&data["labels"]))?;
            classification(out, data)?;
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
            if let Some(url) = data["wave_url"].as_str() {
                writeln!(out, "Wave issue: {url}")?;
            }
            if [&data["state"], &data["github"]["state"]]
                .iter()
                .any(|state| {
                    state
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case("closed"))
                })
            {
                writeln!(out, "Application unavailable: issue is closed")?;
            } else if wave_completed(data) {
                writeln!(
                    out,
                    "Application unavailable: Wave records completion or settlement"
                )?;
            } else if let Some(url) = data["apply_url"].as_str() {
                writeln!(out, "Application form: {url}")?;
            }
            if let (Some(repo), Some(number)) = (repo_name(data), github_issue_number(data)) {
                writeln!(
                    out,
                    "GitHub issue: https://github.com/{}/issues/{number}",
                    clean(repo)
                )?;
            }
            if let Some(github) = data.get("github") {
                if data["github_missing"] == true {
                    writeln!(out, "GitHub: not found (see warnings)")?;
                } else {
                    for line in github_lines(github, repo_name(data)) {
                        writeln!(out, "{line}")?;
                    }
                    if let Some(line) = drift_line(data) {
                        writeln!(out, "{line}")?;
                    }
                }
                writeln!(out, "GitHub as of: {}", cell(&data["github_as_of"]))?;
            }
            if body {
                writeln!(out, "\nDescription:")?;
                match data["body"].as_str().filter(|text| !text.trim().is_empty()) {
                    Some(text) => {
                        for line in text.lines() {
                            writeln!(out, "{}", clean(line))?;
                        }
                    }
                    None => writeln!(out, "-")?,
                }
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
                if let Some(note) =
                    wave_core::farm::farm_note(&row[wave_core::farm::AUTHORSHIP_FIELD])
                {
                    writeln!(out, "  ^ {}", clean(&note))?;
                }
            }
            match &report.page {
                Some(page) if rows.is_empty() && !page.total_exact => writeln!(
                    out,
                    "No repositories on page {} of the {} listed so far",
                    page.page, page.total
                )?,
                Some(page) if rows.is_empty() && page.total > 0 => writeln!(
                    out,
                    "No repositories on page {} of {}",
                    page.page, page.pages
                )?,
                _ if rows.is_empty() => writeln!(out, "No matching repositories")?,
                Some(page) => {
                    let qualifier = if page.total_exact {
                        ""
                    } else {
                        " listed so far"
                    };
                    writeln!(
                        out,
                        "{} · {} of {} repositories{qualifier}{} · use one with: dwave issues --repo OWNER/REPO",
                        page.label(),
                        rows.len(),
                        page.total,
                        page.next_hint()
                    )?
                }
                None => {}
            }
            Ok(())
        }
        View::ReposHealth { now } => repos_health(out, color, report, rows, now),
        View::WatchList => {
            let width = rows
                .iter()
                .map(|row| report.watch_label(row).chars().count())
                .max()
                .unwrap_or(36)
                .max(36);
            heading(
                out,
                color,
                &format!("{:<width$} {:<30} NOTE", "ISSUE (WAVE ID)", "ADDED"),
            )?;
            for row in rows {
                writeln!(
                    out,
                    "{:<width$} {:<30} {}",
                    report.watch_label(row),
                    cell(&row["added_at"]),
                    watch_note(row)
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
                writeln!(out, "{action} {}", report.watch_label(row))?;
            }
            Ok(())
        }
        View::Changes => {
            if rows.is_empty() && !report.meta.partial {
                writeln!(out, "No changes")?;
            }
            for row in rows {
                change(out, row, report)?;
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
                    report.watch_label(row),
                    snapshot_cell(&row["snapshot"])
                )?;
                if let Some(changes) = row["changes"].as_array() {
                    for row in changes {
                        change(out, row, report)?;
                    }
                }
            }
            Ok(())
        }
        View::Applied => applied(out, report, color),
        View::ApplicationTimeline => application_timeline(out, report, rows),
        View::ApplicationSummary => application_summary(out, report, rows),
        View::Activity => activity(out, report),
        View::Inspect => crate::inspect::human(out, report),
        View::Triage => crate::triage::human(out, report),
        View::Reconcile => reconcile(out, report, rows),
        View::Awards => crate::awards::human(out, report),
        View::ApplicationChanges => {
            let info = &report.meta.applications.as_ref().unwrap_or(&Value::Null)["changes"];
            writeln!(
                out,
                "Wave {} · application changes",
                cell(&info["wave_number"])
            )?;
            if let Some(github) = info.get("github") {
                writeln!(
                    out,
                    "Linked PRs: {} issue(s) checked · {} unknown · {} truncated{}",
                    cell(&github["checked"]),
                    cell(&github["unknown"]),
                    cell(&github["truncated"]),
                    if github["seeded"] == true {
                        " · baseline saved"
                    } else {
                        ""
                    }
                )?;
            }
            if rows.is_empty() {
                let message = if info["seeded"] == true && info.get("pending").is_some() {
                    "Baseline saved for confirmed applications. Incomplete evidence."
                } else if report.meta.partial || info["complete"] != true {
                    "No confirmed changes. Incomplete evidence."
                } else if info["seeded"] == true {
                    "Baseline saved."
                } else {
                    "No changes."
                };
                writeln!(out, "{message}")?;
            }
            for row in rows {
                if row["type"] == "remaining_changed" {
                    writeln!(
                        out,
                        "Estimated slots remaining: {} → {}",
                        cell(&row["from"]),
                        cell(&row["to"])
                    )?;
                } else if row["type"] == "first_observed_occupied" {
                    writeln!(
                        out,
                        "{}#{}  Newly observed waiting application using a slot  {}",
                        cell(&row["repo"]),
                        cell(&row["number"]),
                        cell(&row["url"])
                    )?;
                } else if row["type"]
                    .as_str()
                    .is_some_and(|kind| kind.starts_with("pr_"))
                {
                    writeln!(
                        out,
                        "{}#{}  {}  {} → {}  ({} · {})  {}",
                        cell(&row["repo"]),
                        cell(&row["number"]),
                        cell(&row["type"]).replace('_', " "),
                        cell(&row["from"]),
                        cell(&row["to"]),
                        cell(&row["relation"]),
                        cell(&row["state"]),
                        cell(&row["url"])
                    )?;
                } else {
                    writeln!(
                        out,
                        "{}#{}  {}  {} → {}  ({})  {}",
                        cell(&row["repo"]),
                        cell(&row["number"]),
                        cell(&row["type"]).replace('_', " "),
                        cell(&row["from"]),
                        cell(&row["to"]),
                        cell(&row["slot_reason"]).replace('_', " "),
                        cell(&row["url"])
                    )?;
                }
            }
            application_gaps(out, &info["gaps"])
        }
    }
}

/// Applications `applied --changes` could not check in this run.
fn application_gaps(out: &mut impl Write, gaps: &Value) -> io::Result<()> {
    let Some(gaps) = gaps.as_array().filter(|gaps| !gaps.is_empty()) else {
        return Ok(());
    };
    writeln!(
        out,
        "Not checked in this run. Missing evidence says nothing about a withdrawal, rejection or free slot:"
    )?;
    for gap in gaps {
        write!(
            out,
            "  {}#{}  {}",
            cell(&gap["repo"]),
            cell(&gap["number"]),
            cell(&gap["reason"]).replace('_', " ")
        )?;
        if let Some(cause) = gap["cause"].as_str() {
            write!(out, " ({})", clean(cause).replace('_', " "))?;
        }
        writeln!(out)?;
    }
    Ok(())
}

fn classification(out: &mut impl Write, issue: &Value) -> io::Result<()> {
    if let Some(categories) = issue["classification"].as_array() {
        for category in categories {
            let reasons = category["reasons"]
                .as_array()
                .into_iter()
                .flatten()
                .map(cell)
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(out, "  Task: {} ({reasons})", cell(&category["category"]))?;
        }
    }
    Ok(())
}

fn activity(out: &mut impl Write, report: &Report) -> io::Result<()> {
    let data = &report.data;
    writeln!(
        out,
        "{} · Wave {}  [{} to {})",
        cell(&data["repo"]),
        cell(&data["wave_number"]),
        cell(&data["start_date"]),
        cell(&data["end_date"])
    )?;
    if report.meta.partial && data["observed_issues"] == 0 {
        writeln!(out, "No assignment history observed. Activity unknown.")?;
    } else {
        writeln!(
            out,
            "{} distinct issues assigned · last assignment {}{}",
            cell(&data["assigned_issues"]),
            cell(&data["last_assignment_at"]),
            if report.meta.partial {
                " (observed sample only)"
            } else {
                ""
            }
        )?;
        writeln!(
            out,
            "{} with unassignments · {} reassigned · {} carried over",
            cell(&data["unassigned_issues"]),
            cell(&data["reassigned_issues"]),
            cell(&data["carryover_issues"])
        )?;
        let duration = data["median_seconds"]
            .as_f64()
            .map(|n| format!("{:.1} min", n / 60.0))
            .unwrap_or_else(|| "unknown".into());
        writeln!(
            out,
            "Median first visible application to assignment: {duration} ({} of {} assigned issues)",
            cell(&data["timing_samples"]),
            cell(&data["assigned_issues"])
        )?;
    }
    writeln!(
        out,
        "Coverage: {} listed · {} verified · {} observed · {} complete · {} cached",
        cell(&data["listed_issues"]),
        cell(&data["verified_issues"]),
        cell(&data["observed_issues"]),
        cell(&data["complete_issues"]),
        cell(&data["cached_issues"])
    )?;
    writeln!(
        out,
        "Complete timelines: {} · complete comments: {} · GitHub requests: {}",
        cell(&data["timelines_complete"]),
        cell(&data["comments_complete"]),
        cell(&data["requests"])
    )?;
    writeln!(
        out,
        "GitHub observations: {} to {}",
        cell(&data["oldest_observation_at"]),
        cell(&data["observed_at"])
    )
}

fn application_summary(out: &mut impl Write, report: &Report, rows: &[Value]) -> io::Result<()> {
    let scope = report.meta.applications.as_ref().unwrap_or(&Value::Null);
    writeln!(
        out,
        "Wave {} · applications for {}",
        cell(&scope["wave_number"]),
        cell(&scope["login"])
    )?;
    let width = name_width(rows.iter().map(|row| &row["repo"]), 16)
        .max(name_width(rows.iter().map(|row| &row["org"]), 0) + 6);
    writeln!(
        out,
        "{:<width$} APPS WAIT MINE OTHER DONE AWARDS  ?  EARNED  ASSIGNED-W  PENDING-W",
        "SCOPE"
    )?;
    for row in rows {
        let name = match row["level"].as_str() {
            Some("repository") => cell(&row["repo"]),
            Some("organization") => format!("{} total", cell(&row["org"])),
            _ => "Wave total".into(),
        };
        let points = &row["points"];
        writeln!(
            out,
            "{name:<width$} {:>4} {:>4} {:>4} {:>5} {:>4} {:>6} {:>2} {:>7} {:>11} {:>10}",
            cell(&row["applications"]),
            cell(&row["waiting"]),
            cell(&row["assigned"]),
            cell(&row["assigned_elsewhere"]),
            cell(&row["completed_unconfirmed"]),
            cell(&row["awarded"]),
            cell(&row["uncertain"]),
            cell(&points["earned"]),
            cell(&points["assigned"]["weighted_points"]),
            cell(&points["pending"]["weighted_points"])
        )?;
    }
    writeln!(out, "MINE includes DONE (awaiting confirmation) and AWARDS. ? marks uncertain cases. -W shows weighted estimates.")
}

fn application_timeline(out: &mut impl Write, report: &Report, rows: &[Value]) -> io::Result<()> {
    let scope = report.meta.applications.as_ref().unwrap_or(&Value::Null);
    writeln!(
        out,
        "Wave {} · application timeline for {}",
        cell(&scope["wave_number"]),
        cell(&scope["login"])
    )?;
    if rows.is_empty() {
        writeln!(out, "No dated applications found")?;
    }
    for row in rows {
        writeln!(
            out,
            "{}#{}  {}{}",
            cell(&row["repo"]),
            cell(&row["number"]),
            cell(&row["issue_url"]),
            if row["partial"] == true {
                "  (incomplete history)"
            } else {
                ""
            }
        )?;
        writeln!(
            out,
            "  Applied {} · wave end {} · current {}",
            cell(&row["applied_at"]),
            cell(&row["wave_end_assignees"]),
            cell(&row["current_assignees"])
        )?;
        let mut entries: Vec<_> = ["applications", "events"]
            .iter()
            .flat_map(|key| row[*key].as_array().into_iter().flatten())
            .collect();
        entries.sort_by_key(|entry| wave_time(&entry["at"]));
        for entry in entries {
            write!(out, "  {}  ", cell(&entry["at"]))?;
            if let Some(kind) = entry["kind"].as_str() {
                write!(
                    out,
                    "{} {} by {}",
                    clean(kind),
                    cell(&entry["assignee"]),
                    cell(&entry["actor"])
                )?;
                if kind == "assigned" {
                    write!(
                        out,
                        " · applicants {} · your position {} · assignee position {}",
                        cell(&entry["visible_applicant_count"]),
                        cell(&entry["selected_user_position"]),
                        cell(&entry["assignee_position"])
                    )?;
                }
            } else {
                write!(
                    out,
                    "{} applied  {}",
                    cell(&entry["login"]),
                    cell(&entry["url"])
                )?;
            }
            writeln!(out)?;
        }
    }
    Ok(())
}

fn reconcile(out: &mut impl Write, report: &Report, rows: &[Value]) -> io::Result<()> {
    let summary = &report.meta.applications.as_ref().unwrap_or(&Value::Null)["reconciliation"];
    writeln!(
        out,
        "Wave {} · confirmed points {}",
        cell(&summary["wave_number"]),
        cell(&summary["points_earned"])
    )?;
    for (key, label) in [
        ("awarded", "Confirmed awards"),
        (
            "completed_unconfirmed",
            "Completed without a confirmed award",
        ),
        ("open", "Open work"),
        ("ambiguous", "Ambiguous records"),
    ] {
        writeln!(out, "{label} ({})", cell(&summary[key]))?;
        for row in rows.iter().filter(|row| row["reconciliation"] == key) {
            write!(out, "  {}#{}  ", cell(&row["repo"]), cell(&row["number"]))?;
            if key == "awarded" {
                write!(out, "{} points  ", cell(&row["points_earned"]))?;
            }
            write!(
                out,
                "{}",
                cell(&row["reconciliation_reason"]).replace('_', " ")
            )?;
            for url in [&row["evidence_url"], &row["pr_url"]] {
                if let Some(url) = url.as_str() {
                    write!(out, "  {}", clean(url))?;
                }
            }
            writeln!(out)?;
        }
    }
    Ok(())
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

fn change(out: &mut impl Write, row: &Value, report: &Report) -> io::Result<()> {
    write!(
        out,
        "{}  {}  {}",
        cell(&row["taken_at"]),
        report.watch_label(row),
        cell(&row["type"]).replace('_', " ")
    )?;
    if row.get("from").is_some() || row.get("to").is_some() {
        let side: fn(&Value) -> String = if row["type"] == "github_changed" {
            github_summary
        } else {
            cell
        };
        write!(out, "  {} → {}", side(&row["from"]), side(&row["to"]))?;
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
    if measured["schedule"] == true {
        parts.push("wave schedule");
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
        ("schedule", "wave schedule"),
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
        (None, ..) => match plan["auto_max_requests"].as_u64() {
            Some(raised) => format!(
                "; more than the request budget, so the run raises it to {raised} (--max-requests caps it)"
            ),
            None => String::new(),
        },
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
        _ if issue[WAVE_HAS_PR_FIELD] == true => "yes",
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

/// The verdict on an issue row: `[GitHub: available]`, `[GitHub: taken:
/// open PR #12]`, `[GitHub: not found]` when GitHub has no such issue, or
/// `[GitHub unavailable]` when the check failed.
fn github_label(issue: &Value, show_history: bool) -> String {
    let Some(github) = issue.get("github") else {
        return String::new();
    };
    let status = github_status(github);
    match status
        .as_ref()
        .and_then(|status| status.verdict(repo_name(issue)))
    {
        Some(verdict) => format!(
            " [GitHub: {}{}]",
            clean(&verdict.replace(" on GitHub", "")),
            status
                .as_ref()
                .filter(|_| show_history)
                .map_or_else(String::new, applicants_note)
        ),
        None if issue["github_missing"] == true => " [GitHub: not found]".into(),
        None if github.is_null() => " [GitHub unavailable]".into(),
        // A record without a verdict, as stored before 0.3.2.
        None => format!(
            " [GitHub: {}, {} assignee(s), {} PR(s)]",
            cell(&github["state"]),
            github["assignees"].as_array().map_or(0, Vec::len),
            github["linked_prs"].as_array().map_or(0, Vec::len),
        ),
    }
}

/// ` · 2 applicants` when GitHub shows Drips application comments.
fn applicants_note(status: &GhIssueStatus) -> String {
    match status.applications.as_ref().map_or(0, |found| found.count) {
        0 => String::new(),
        1 => " · 1 applicant".into(),
        count => format!(" · {count} applicants"),
    }
}

/// `issue show --github`: who applied through Drips, as GitHub comments
/// show it. `None` when the comments were not read.
fn applicants_line(status: &GhIssueStatus) -> Option<String> {
    let found = status.applications.as_ref()?;
    let window = if found.truncated {
        format!(" (incomplete history, up to {COMMENTS} recent comments via GraphQL)")
    } else {
        String::new()
    };
    Some(match (&found.first_at, &found.latest_at) {
        (Some(first), Some(latest)) => format!(
            "GitHub applicants: {} distinct ({}) · first {} · latest {}{window}",
            found.count,
            clean(&found.applicants.join(", ")),
            first.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            latest.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        ),
        (_, Some(latest)) if !found.applicants.is_empty() => format!(
            "GitHub applicants: {} (latest {}){window}",
            clean(&found.applicants.join(", ")),
            latest.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        ),
        _ if !found.applicants.is_empty() => format!(
            "GitHub applicants: {}{window}",
            clean(&found.applicants.join(", "))
        ),
        _ if found.truncated => format!("GitHub applicants: none visible{window}"),
        _ => "GitHub applicants: none".into(),
    })
}

/// The reasons in a row's `github_drift`, in words.
fn drift_line(issue: &Value) -> Option<String> {
    let reasons: Vec<Drift> = serde_json::from_value(issue.get("github_drift")?.clone()).ok()?;
    let words: Vec<_> = reasons.iter().map(|reason| reason.describe()).collect();
    (!words.is_empty()).then(|| format!("GitHub disagrees with Wave: {}", words.join("; ")))
}

/// A `github` value as the status it stores, if it is one.
fn github_status(value: &Value) -> Option<GhIssueStatus> {
    serde_json::from_value(value.clone()).ok()
}

/// One linked pull request: `#12 open draft, closes this issue`. Pull
/// requests of `repo` are named by number alone.
fn pull_request(pr: &GhPr, repo: Option<&str>) -> String {
    let draft = if pr.draft { " draft" } else { "" };
    let role = match (pr.closes, pr.claims) {
        (Some(true), _) => ", closes this issue",
        (_, true) => ", mentions this issue",
        _ => "",
    };
    clean(&format!("{} {}{draft}{role}", pr.label(repo), pr.state))
}

/// `issue show --github`: the verdict first, then the facts behind it.
fn github_lines(github: &Value, repo: Option<&str>) -> Vec<String> {
    let Some(status) = github_status(github) else {
        return vec![if github.is_null() {
            "GitHub: unavailable (see warnings)".into()
        } else {
            format!("GitHub: {}", github_summary(github))
        }];
    };
    let mut lines = Vec::new();
    if let Some(verdict) = status.verdict(repo) {
        lines.push(format!("GitHub: {}", clean(&verdict)));
    }
    lines.push(format!("GitHub state: {}", clean(&status.state)));
    lines.push(format!(
        "GitHub assignees: {}",
        if status.assignees.is_empty() {
            "none".into()
        } else {
            clean(&status.assignees.join(", "))
        }
    ));
    lines.extend(applicants_line(&status));
    match &status.prs {
        Some(prs) if !prs.is_empty() => {
            for pr in prs {
                lines.push(format!(
                    "GitHub PR: {}  {}",
                    pull_request(pr, repo),
                    clean(&pr.url)
                ));
            }
        }
        None if !status.linked_prs.is_empty() => {
            for url in &status.linked_prs {
                lines.push(format!("GitHub PR: {}", clean(url)));
            }
        }
        // The issue is taken whatever they are, and they could not be read.
        None if status.truncated => lines.push("GitHub PRs: not read".into()),
        _ if status.truncated => {
            lines.push(format!("GitHub PRs: none found ({})", timeline_note()))
        }
        _ => lines.push("GitHub PRs: none".into()),
    }
    // GitHub also supplies closing pull requests independently of this window.
    if status.truncated && status.prs.as_ref().is_some_and(|prs| !prs.is_empty()) {
        lines.push(format!("GitHub PRs: {}", timeline_note()));
    }
    lines
}

/// What a list of pull requests may lack when the issue's timeline is
/// longer than one check reads.
fn timeline_note() -> String {
    format!("incomplete PR history (up to {TIMELINE_EVENTS} timeline events and {CLOSING_PRS} closing PRs)")
}

/// A GitHub status on one line, for change and history rows:
/// `open; no assignee; PR o/r#12 open, closes this issue; taken: open PR o/r#12`.
fn github_summary(github: &Value) -> String {
    let Some(status) = github_status(github) else {
        return if github.is_null() {
            "-".into()
        } else {
            cell(github)
        };
    };
    let mut parts = vec![
        status.state.clone(),
        if status.assignees.is_empty() {
            "no assignee".into()
        } else {
            format!("assigned to {}", status.assignees.join(", "))
        },
    ];
    let prs: Vec<_> = match &status.prs {
        Some(prs) => prs.iter().map(|pr| pull_request(pr, None)).collect(),
        None => status.linked_prs.clone(),
    };
    parts.push(match (prs.is_empty(), status.truncated) {
        (true, false) => "no PR".into(),
        (true, true) if status.prs.is_none() => "PRs not read".into(),
        (true, true) => format!("no PR found ({})", timeline_note()),
        (false, false) => format!("PR {}", prs.join(", PR ")),
        (false, true) => format!("PR {} ({})", prs.join(", PR "), timeline_note()),
    });
    let applicants = applicants_note(&status);
    if let Some(count) = applicants.strip_prefix(" · ") {
        parts.push(count.to_owned());
    }
    parts.extend(status.verdict(None));
    clean(&parts.join("; "))
}

/// A watch snapshot with its GitHub status in words instead of nested JSON.
fn snapshot_cell(snapshot: &Value) -> String {
    let mut snapshot = snapshot.clone();
    if let Some(github) = snapshot
        .get_mut("github")
        .filter(|github| !github.is_null())
    {
        *github = Value::String(github_summary(github));
    }
    cell(&snapshot)
}

/// What the GitHub check did to an issue listing or rollup.
fn github_footer(out: &mut impl Write, report: &Report) -> io::Result<()> {
    let Some(check) = &report.meta.github_check else {
        return Ok(());
    };
    let scope = match check.scope {
        CheckScope::Listed => "listed",
        CheckScope::Matching => "matching",
        CheckScope::New => "new",
    };
    let mut parts = vec![format!(
        "{} of {} {scope} issue(s) checked",
        check.verified, check.issues
    )];
    if let Some(bound) = &check.applicants {
        parts.push(format!(
            "{} over {} visible applicant(s), {} with unresolved applicant limits",
            bound.over_limit, bound.max, bound.unknown
        ));
    }
    if check.taken > 0 {
        let reasons: Vec<_> = [
            (check.taken_by.closing_pr, "open PR"),
            (check.taken_by.referencing_pr, "PR mention"),
            (check.taken_by.assignee, "assigned"),
            (check.taken_by.closed, "closed"),
        ]
        .into_iter()
        .filter(|(issues, _)| *issues > 0)
        .map(|(issues, reason)| format!("{issues} {reason}"))
        .collect();
        parts.push(format!(
            "{} taken{} ({})",
            check.taken,
            if check.filtered
                && check
                    .applicants
                    .as_ref()
                    .is_none_or(|a| a.requires_available)
            {
                " and left out"
            } else {
                ""
            },
            reasons.join(", ")
        ));
    } else if check.applicants.is_none() {
        parts.push("none taken".into());
    }
    if check.missing > 0 {
        parts.push(format!(
            "{} not found on GitHub{}",
            check.missing,
            if check.filtered { " and left out" } else { "" }
        ));
    }
    if check.unverified > 0 {
        parts.push(format!(
            "{} could not be checked{}",
            check.unverified,
            match check.scope {
                CheckScope::Matching => " and left out",
                CheckScope::New => " and wait for the next run",
                CheckScope::Listed => "",
            }
        ));
    }
    if check.unchecked > 0 {
        parts.push(format!(
            "{} not checked yet (use --all or --group-by repo to check every match)",
            check.unchecked
        ));
    }
    if check.drift > 0 {
        let reasons: Vec<_> = [
            (check.drift_by.assignee, "assigned"),
            (check.drift_by.pr, "open PR"),
            (check.drift_by.closed, "closed"),
            (check.drift_by.applications, "with applicants"),
        ]
        .into_iter()
        .filter(|(issues, _)| *issues > 0)
        .map(|(issues, reason)| format!("{issues} {reason}"))
        .collect();
        parts.push(format!(
            "{} out of date on Wave ({})",
            check.drift,
            reasons.join(", ")
        ));
    }
    writeln!(out, "GitHub: {}", parts.join(" · "))
}

/// The GitHub requests a `--github` run adds to the Wave ones.
fn github_cost(plan: &Value) -> Option<String> {
    let cost = plan["next_run"].get("github")?;
    let batch = cost["batch_size"].as_u64().unwrap_or(100);
    let amount = match (cost["requests"].as_u64(), cost["bound"].as_str()) {
        (Some(requests), Some("exact")) => count(requests, "request"),
        (Some(requests), Some("at_most")) => format!("at most {}", count(requests, "request")),
        (Some(requests), Some("at_least")) => format!("{requests} or more requests"),
        (Some(requests), _) => format!("~{}", count(requests, "request")),
        (None, _) => "unknown".into(),
    };
    let mut notes = Vec::new();
    match cost["issues"].as_u64() {
        Some(issues) => notes.push(format!(
            "{} to check, {} of them cached",
            count(issues, "issue"),
            cost["cached"].as_u64().unwrap_or(0)
        )),
        None => notes.push("the matching issues are not cached yet".into()),
    }
    let authenticated = cost["authenticated"].as_bool() == Some(true);
    notes.push(if authenticated {
        format!("{batch} issues per request")
    } else {
        "no GitHub token: about 2 requests per issue".into()
    });
    let wave = plan["next_run"]["requests"].as_u64();
    let budget = match (
        cost["requests"].as_u64(),
        wave,
        plan["max_requests"].as_u64(),
    ) {
        (Some(github), Some(wave), Some(budget)) if github > 0 && github + wave > budget => {
            let warning = if authenticated {
                "with the Wave requests that is more than the request budget"
            } else {
                "the estimated total including Wave requests exceeds the request budget"
            };
            format!(
                "; {warning}: rerun to continue, or use --max-requests {}",
                (github + wave).next_multiple_of(10)
            )
        }
        _ => String::new(),
    };
    Some(format!("{amount} ({}){budget}", notes.join("; ")))
}

/// `dwave applied`: the applications, then the counts per organization.
fn applied(out: &mut impl Write, report: &Report, color: bool) -> io::Result<()> {
    let rows = report
        .data
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let summary = report.meta.applications.as_ref().unwrap_or(&Value::Null);
    let login = cell(&summary["login"]);
    if rows.is_empty() {
        writeln!(out, "No applications found for {login}")?;
    } else {
        let references: Vec<_> = rows
            .iter()
            .map(|row| format!("{}#{}", cell(&row["repo"]), cell(&row["number"])))
            .collect();
        let width = references
            .iter()
            .map(|reference| reference.chars().count())
            .max()
            .unwrap_or(0)
            .max(24);
        heading(
            out,
            color,
            &format!(
                "{:<8} {:<width$} {:<6} {:<4} {:<18} {:<16} {:<11} {:<16} {:<14} {:>6} {:>5} {:>8} {:>7}  TITLE",
                "STATUS",
                "REPO#ISSUE",
                "STATE",
                "SLOT",
                "REASON",
                "APPLIED (UTC)",
                "WAVE ID",
                "WAVE READ (UTC)",
                "SOURCE",
                "POINTS",
                "MULT",
                "WEIGHTED",
                "EARNED"
            ),
        )?;
        for (row, reference) in rows.iter().zip(references) {
            let utc = |date: &Value| {
                date.as_str()
                    .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                    .map_or_else(
                        || "-".to_owned(),
                        |at| at.with_timezone(&Utc).format("%Y-%m-%d %H:%M").to_string(),
                    )
            };
            let applied = utc(&row["applied_at"]);
            let fetched = utc(&row["wave_fetched_at"]);
            let source = match row["wave_refresh_fallback"].as_str() {
                Some("skipped_budget") => "cached/budget".to_owned(),
                Some("error") => "cached/error".to_owned(),
                _ => cell(&row["wave_lookup"]),
            };
            let slot = match row["counts_toward_limit"].as_bool() {
                Some(true) => "yes",
                Some(false) => "no",
                None => "?",
            };
            // An issue Wave does not have is marked; one not looked up is
            // blank, and a warning says why.
            let wave_id = if row["wave_lookup"] == "not_in_wave" {
                "not in Wave".to_owned()
            } else {
                fit(&cell(&row["wave_id"]), 8)
            };
            writeln!(
                out,
                "{:<8} {reference:<width$} {:<6} {slot:<4} {:<18} {applied:<16} {wave_id:<11} {fetched:<16} {source:<14} {:>6} {:>5} {:>8} {:>7}  {}",
                cell(&row["status"]),
                cell(&row["state"]),
                cell(&row["slot_reason"]),
                cell(&row["points"]),
                multiplier(&row["points_multiplier"]),
                cell(&row["weighted_points"]),
                cell(&row["points_earned"]),
                fit(&cell(&row["title"]), 80),
            )?;
        }
    }
    let window = &summary["window"];
    let span = match (window["since"].as_str(), window["until"].as_str()) {
        (Some(since), Some(until)) => format!(" from {since} until {until}"),
        (Some(since), None) => format!(" since {since}"),
        _ => String::new(),
    };
    writeln!(
        out,
        "{} by {login}{span} · {} pending · {} assigned · {} closed",
        count(summary["applications"].as_u64().unwrap_or(0), "application"),
        cell(&summary["pending"]),
        cell(&summary["assigned"]),
        cell(&summary["closed"]),
    )?;
    let slots = &summary["slots"];
    let mut occupied = cell(&slots["occupied"]);
    if slots["scope"] == "active_wave" {
        occupied.push_str(&format!("/{}", cell(&slots["limit"])));
    }
    let capacity = slots["remaining"].as_u64().map_or_else(
        || "remaining unknown".to_owned(),
        |free| format!("{free} remaining"),
    );
    writeln!(
        out,
        "Estimated slots in view: {occupied} occupied ({} waiting + {} assigned) · {} unknown · {capacity}",
        cell(&slots["waiting"]),
        cell(&slots["assigned"]), cell(&slots["unknown"]),
    )?;
    writeln!(out, "Check the Drips dashboard for actual limits. Only a complete view of the active wave can estimate remaining slots.")?;
    let orgs = summary["orgs"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if !orgs.is_empty() {
        let estimate = |value: &Value| {
            format!(
                "{}/{}",
                cell(&value["points"]),
                cell(&value["weighted_points"])
            )
        };
        let points = &summary["points"];
        writeln!(
            out,
            "Known points: {} earned · {} assigned · {} pending (base/weighted)",
            cell(&points["earned"]),
            estimate(&points["assigned"]),
            estimate(&points["pending"]),
        )?;
        let width = name_width(orgs.iter().map(|org| &org["org"]), 24);
        let per_wave = matches!(slots["scope"].as_str(), Some("active_wave" | "other_wave"));
        let cap = if per_wave { "  WAVE CAP" } else { "" };
        heading(
            out,
            color,
            &format!(
                "{:<width$} {:>7} {:>7} {:>8} {:>6}{cap} {:>7} {:>13} {:>13}",
                "ORGANIZATION",
                "APPLIED",
                "PENDING",
                "ASSIGNED",
                "CLOSED",
                "EARNED",
                "ASSIGNED PTS",
                "PENDING PTS"
            ),
        )?;
        for org in orgs {
            let cap = if per_wave {
                format!(
                    "  {:>6}/{}",
                    cell(&org["wave_assigned"]),
                    cell(&summary["org_assigned_limit"])
                )
            } else {
                String::new()
            };
            writeln!(
                out,
                "{:<width$} {:>7} {:>7} {:>8} {:>6}{cap} {:>7} {:>13} {:>13}",
                cell(&org["org"]),
                cell(&org["applications"]),
                cell(&org["pending"]),
                cell(&org["assigned"]),
                cell(&org["closed"]),
                cell(&org["points"]["earned"]),
                estimate(&org["points"]["assigned"]),
                estimate(&org["points"]["pending"]),
            )?;
        }
        if !per_wave {
            writeln!(out, "Use --wave current or --wave N to check the per-organization limit for a single wave.")?;
        }
    }
    Ok(())
}

/// What `--exclude-applied` left out of an issue listing or rollup.
fn applied_footer(out: &mut impl Write, report: &Report) -> io::Result<()> {
    let Some(check) = &report.meta.applied_check else {
        return Ok(());
    };
    let left_out =
        check["excluded"].as_u64().unwrap_or(0) + check["confirmed"].as_u64().unwrap_or(0);
    let mut line = format!(
        "Applied: {left_out} issue(s) you applied to left out ({} known application(s) of {})",
        cell(&check["applications"]),
        cell(&check["login"])
    );
    if let Some(unconfirmed) = check["unconfirmed"].as_u64().filter(|count| *count > 0) {
        line.push_str(&format!(
            " · {unconfirmed} listed issue(s) not checked for an application of the last few minutes"
        ));
    }
    writeln!(out, "{line}")
}

/// The GitHub requests `--exclude-applied` adds to the run.
fn applied_cost(plan: &Value) -> Option<String> {
    let cost = plan["next_run"]
        .get("applied")
        .or_else(|| plan.get("applied"))?;
    let amount = match (cost["requests"].as_u64(), cost["bound"].as_str()) {
        (Some(requests), Some("exact")) => count(requests, "request"),
        (Some(requests), Some("at_most")) => format!("at most {}", count(requests, "request")),
        (Some(requests), _) => format!("~{}", count(requests, "request")),
        (None, _) => "unknown".into(),
    };
    let mut notes = Vec::new();
    if cost["identity"]
        .as_u64()
        .is_some_and(|requests| requests > 0)
    {
        notes.push("1 to read the token's login".to_owned());
    }
    match cost["search"].as_u64() {
        Some(0) if cost["cached"].as_bool() == Some(true) => {
            notes.push("search for applications cached".into())
        }
        Some(0) => notes.push("offline: cached applications only".into()),
        Some(pages) => notes.push(format!("{} of GitHub search", count(pages, "page"))),
        None => notes.push("1 or more pages of GitHub search".into()),
    }
    match cost["comments"].as_u64() {
        Some(0) => {}
        Some(requests) => notes.push(format!(
            "up to {} to read the listed issues' comments",
            count(requests, "request")
        )),
        None => notes.push("comment reads for every listed issue".into()),
    }
    // Without a token a cached login still serves; only a missing one fails.
    if cost["authenticated"].as_bool() != Some(true) && cost["login_known"].as_bool() != Some(true)
    {
        notes.push("no GitHub token: needs one to know your login".into());
    }
    Some(format!("{amount} ({})", notes.join("; ")))
}

/// A watch entry's note, marked when `watch list --applied` checked it.
fn watch_note(row: &Value) -> String {
    let note = cell(&row["note"]);
    let Some(applied) = row.get("applied") else {
        return note;
    };
    let mark = match applied.as_bool() {
        Some(true) => match row["applied_at"].as_str() {
            Some(at) => format!("[applied {}]", at.get(..10).unwrap_or(at)),
            None => "[applied]".into(),
        },
        Some(false) => "[not applied]".into(),
        None => "[applied: unknown]".into(),
    };
    if row["note"].is_null() {
        mark
    } else {
        format!("{mark} {note}")
    }
}

/// The repository table with merge health, and a footer on what it cost.
fn repos_health(
    out: &mut impl Write,
    color: bool,
    report: &Report,
    rows: &[Value],
    now: DateTime<Utc>,
) -> io::Result<()> {
    let width = name_width(
        rows.iter().map(|row| &row["repo"]["gitHubRepoFullName"]),
        32,
    );
    heading(
        out,
        color,
        &format!(
            "{:<width$} {:>8} {:>9} {:>10} {:>7} {:>7} {:>7} {:>6} {:>8} {:>10}  HEALTHY",
            "REPO",
            "ALL OPEN",
            "AVAILABLE",
            "MERGED 30D",
            "MEDIAN",
            "P75",
            "AUTHORS",
            "CLOSED",
            "OPEN PRS",
            "LAST MERGE",
        ),
    )?;
    for row in rows {
        let health = &row[HEALTH_FIELD];
        let known = !health.is_null();
        let merged = match health["merged_prs"].as_u64() {
            Some(count) if health["merged_prs_capped"] == true => format!("{count}+"),
            Some(count) => count.to_string(),
            None => "-".into(),
        };
        let closed = health["closed_unmerged_share"]
            .as_f64()
            .map_or_else(|| "-".into(), |share| format!("{:.0}%", share * 100.0));
        let last = health["last_merged_at"]
            .as_str()
            .and_then(|time| time.parse::<DateTime<Utc>>().ok())
            .map_or_else(
                || if known { "never".into() } else { "-".into() },
                |time| format!("{}d ago", (now - time).num_days().max(0)),
            );
        let verdict = if !known {
            "-"
        } else if health["archived"] == true {
            "archived"
        } else if health["healthy"] == true {
            "yes"
        } else {
            "no"
        };
        writeln!(
            out,
            "{:<width$} {:>8} {:>9} {:>10} {:>7} {:>7} {:>7} {:>6} {:>8} {:>10}  {verdict}",
            cell(&row["repo"]["gitHubRepoFullName"]),
            cell(&row["issueCount"]),
            cell(&row[AVAILABLE_FIELD]["issues"]),
            merged,
            hours(&health["median_merge_hours"]),
            hours(&health["p75_merge_hours"]),
            cell(&health["outside_authors"]),
            closed,
            cell(&health["open_prs"]),
            last,
        )?;
        if let Some(note) = wave_core::farm::farm_note(&row[wave_core::farm::AUTHORSHIP_FIELD]) {
            writeln!(out, "  ^ {}", clean(&note))?;
        }
    }
    match &report.page {
        Some(page) if rows.is_empty() && !page.total_exact => writeln!(
            out,
            "No repositories on page {} of the {} listed so far",
            page.page, page.total
        )?,
        Some(page) if rows.is_empty() && page.total > 0 => writeln!(
            out,
            "No repositories on page {} of {}",
            page.page, page.pages
        )?,
        _ if rows.is_empty() => writeln!(out, "No matching repositories")?,
        Some(page) => {
            let qualifier = if page.total_exact {
                ""
            } else {
                " listed so far"
            };
            writeln!(
                out,
                "{} · {} of {} repositories{qualifier}{} · use one with: dwave issues --repo OWNER/REPO",
                page.label(),
                rows.len(),
                page.total,
                page.next_hint()
            )?;
        }
        None => {}
    }
    if let Some(check) = &report.meta.health_check {
        if let Some(candidates) = &check.candidates {
            writeln!(
                out,
                "Merge speed: ranked {} of {} matching repositories, taken in {} order (--candidates {})",
                candidates.ranked,
                candidates.matching,
                candidates.order.replace('_', " "),
                candidates.limit
            )?;
        }
        let requests = if check.requests == 1 {
            "request"
        } else {
            "requests"
        };
        writeln!(
            out,
            "Health (GitHub, last 30 days): {} of {} repositories known ({} cached, {} fetched, {} stale) · {} GitHub {requests}, {} repositories per request",
            check.repos - check.unavailable,
            check.repos,
            check.cached,
            check.fetched,
            check.stale,
            check.requests,
            check.batch_size,
        )?;
    }
    Ok(())
}

/// Hours to merge, in days past two days.
fn hours(value: &Value) -> String {
    match value.as_f64() {
        Some(hours) if hours >= 48.0 => format!("{:.1}d", hours / 24.0),
        Some(hours) => format!("{hours:.1}h"),
        None => "-".into(),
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

pub(crate) fn fit(text: &str, max: usize) -> String {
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
    fn pr_label_follows_waves_classification_over_a_missing_link() {
        let mut issue = json!({ "prLink": null });
        assert_eq!(pr_label(&issue), "no");
        issue[WAVE_HAS_PR_FIELD] = json!(true);
        assert_eq!(pr_label(&issue), "yes");
    }

    #[test]
    fn issue_table_keeps_long_repository_references_copyable() {
        let long_repo = "organization-with-a-long-name/repository-with-a-long-name";
        let report = Report::new(
            View::Issues { weighted: false },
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
            View::Issues { weighted: false },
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

    fn rendered(report: &Report) -> String {
        let mut out = Vec::new();
        human(&mut out, report, false).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn missing_history_cannot_establish_zero_assignments() {
        let mut report = Report::new(
            View::Activity,
            json!({
                "verified_issues": 3, "observed_issues": 0, "assigned_issues": 0
            }),
            None,
        );
        report.meta.partial = true;
        let output = rendered(&report);
        assert!(output.contains("Activity unknown"));
        assert!(!output.contains("0 distinct issues assigned"));
    }

    #[test]
    fn incomplete_pr_checks_never_look_like_quiet_scans() {
        let mut report = Report::new(View::ApplicationChanges, json!([]), None);
        report.meta.applications = Some(json!({"changes":{
            "wave_number": 3, "complete": true, "seeded": false,
            "github": {"checked": 2, "unknown": 1, "truncated": 0}
        }}));
        report.meta.partial = true;
        let output = rendered(&report);
        assert!(output.contains("1 unknown"));
        assert!(output.contains("Incomplete evidence"));
        assert!(!output.contains("No changes."));
        report.data = json!([{"type":"pr_state_changed","repo":"org/project","number":2,
            "from":"open","to":"merged","relation":"mention","state":"merged",
            "url":"https://github.com/org/project/pull/8"}]);
        let output = rendered(&report);
        assert!(output.contains("mention"));
        assert!(output.contains("open → merged"));
        assert!(output.contains("https://github.com/org/project/pull/8"));
    }

    fn pull(number: u64, state: &str, draft: bool, closes: Option<bool>) -> GhPr {
        let url = format!("https://github.com/org/project/pull/{number}");
        GhPr::new(url, state, draft, closes)
    }

    fn github(state: &str, assignees: &[&str], prs: Vec<GhPr>) -> Value {
        let assignees = assignees.iter().map(|login| (*login).to_owned());
        serde_json::to_value(GhIssueStatus::new("org/project", state, assignees, prs)).unwrap()
    }

    fn github_part(output: &str) -> Vec<&str> {
        output
            .lines()
            .filter(|line| line.starts_with("GitHub") && !line.starts_with("GitHub issue:"))
            .collect()
    }

    #[test]
    fn issue_show_prints_the_github_status_as_lines_with_a_verdict() {
        let issue = |github: Value| {
            Report::new(
                View::Issue { body: false },
                json!({
                    "id": "7c4bb135-e268-4f05-8c7b-a295195ae2db", "title": "Fix it",
                    "repo": { "gitHubRepoFullName": "Org/Project" }, "gitHubIssueNumber": 7,
                    "github": github, "github_as_of": "2026-12-10T08:00:00Z",
                }),
                None,
            )
        };
        let mut elsewhere = pull(3, "merged", false, Some(false));
        elsewhere.url = "https://github.com/else/where/pull/3".into();
        let taken = rendered(&issue(github(
            "open",
            &[],
            vec![
                pull(12, "open", true, Some(true)),
                pull(9, "closed", false, Some(true)),
                pull(14, "open", false, Some(false)),
                elsewhere,
            ],
        )));
        assert_eq!(
            github_part(&taken),
            [
                "GitHub: taken: open draft PR #12",
                "GitHub state: open",
                "GitHub assignees: none",
                "GitHub PR: else/where#3 merged  https://github.com/else/where/pull/3",
                "GitHub PR: #12 open draft, closes this issue  https://github.com/org/project/pull/12",
                "GitHub PR: #14 open, mentions this issue  https://github.com/org/project/pull/14",
                "GitHub PR: #9 closed, closes this issue  https://github.com/org/project/pull/9",
                "GitHub as of: 2026-12-10T08:00:00Z",
            ]
        );
        assert!(
            !taken.contains('{') && !taken.contains("linked_prs"),
            "{taken}"
        );

        // Names come from GitHub: control characters never reach the terminal.
        let assigned = rendered(&issue(github("open", &["al\u{1b}[31m", "bo"], vec![])));
        assert_eq!(
            github_part(&assigned),
            [
                "GitHub: taken: assigned to al [31m, bo",
                "GitHub state: open",
                "GitHub assignees: al [31m, bo",
                "GitHub PRs: none",
                "GitHub as of: 2026-12-10T08:00:00Z",
            ]
        );
        let free = rendered(&issue(github(
            "open",
            &[],
            vec![pull(9, "merged", false, Some(true))],
        )));
        assert_eq!(github_part(&free)[0], "GitHub: available on GitHub");
        let closed = rendered(&issue(github("closed", &[], vec![])));
        assert_eq!(github_part(&closed)[0], "GitHub: taken: closed on GitHub");
        // GitHub did not say whether the open pull request closes the issue.
        let mut outside = pull(7, "open", false, None);
        outside.url = "https://github.com/else/where/pull/7".into();
        let unknown = rendered(&issue(github("open", &[], vec![outside])));
        assert_eq!(
            github_part(&unknown)[..4],
            [
                "GitHub: unknown: open PR else/where#7 may close this issue",
                "GitHub state: open",
                "GitHub assignees: none",
                "GitHub PR: else/where#7 open  https://github.com/else/where/pull/7",
            ]
        );
        assert!(!unknown.contains("available"), "{unknown}");

        // Only the latest link events of a busy issue are read, so the list
        // of pull requests says that it may not be all of them.
        let busy = |assignees: &[&str], prs: Vec<GhPr>| {
            let mut github = github("open", assignees, prs);
            github["truncated"] = json!(true);
            github["available"] = Value::Null;
            rendered(&issue(github))
        };
        let none = busy(&[], vec![]);
        assert_eq!(
            github_part(&none)[..4],
            [
                "GitHub: unknown: more linked activity than one check reads",
                "GitHub state: open",
                "GitHub assignees: none",
                "GitHub PRs: none found (incomplete PR history (up to 100 timeline events and 25 closing PRs))",
            ]
        );
        let some = busy(&[], vec![pull(9, "merged", false, Some(true))]);
        assert_eq!(
            github_part(&some)[3..5],
            [
                "GitHub PR: #9 merged, closes this issue  https://github.com/org/project/pull/9",
                // The pull request closes the issue, which GitHub reports
                // apart from the timeline: the note is about what was read,
                // not about where each line came from.
                "GitHub PRs: incomplete PR history (up to 100 timeline events and 25 closing PRs)",
            ]
        );
        for line in github_part(&free).iter().chain(&github_part(&closed)) {
            assert!(!line.contains("link events"), "{line}");
        }
        // A closed or assigned issue whose pull requests could not be read.
        let mut unread = github("closed", &[], vec![]);
        unread["truncated"] = json!(true);
        unread["prs"] = Value::Null;
        assert_eq!(
            github_part(&rendered(&issue(unread.clone())))[..4],
            [
                "GitHub: taken: closed on GitHub",
                "GitHub state: closed",
                "GitHub assignees: none",
                "GitHub PRs: not read",
            ]
        );
        assert_eq!(
            github_summary(&unread),
            "closed; no assignee; PRs not read; taken: closed on GitHub"
        );

        let mut failed = issue(Value::Null);
        failed.data["github_as_of"] = Value::Null;
        assert_eq!(
            github_part(&rendered(&failed)),
            ["GitHub: unavailable (see warnings)", "GitHub as of: -"]
        );
        failed.data["github_missing"] = json!(true);
        assert_eq!(
            github_part(&rendered(&failed)),
            ["GitHub: not found (see warnings)", "GitHub as of: -"]
        );
        // A record from before 0.3.2 has no verdict to print.
        let old = rendered(&issue(json!({
            "state": "open", "assignees": ["al"],
            "linked_prs": ["https://github.com/org/project/pull/9"],
        })));
        assert_eq!(
            github_part(&old)[..3],
            [
                "GitHub state: open",
                "GitHub assignees: al",
                "GitHub PR: https://github.com/org/project/pull/9",
            ]
        );
        // Without --github nothing is printed about it.
        let mut plain = issue(Value::Null);
        plain.data.as_object_mut().unwrap().remove("github");
        assert!(github_part(&rendered(&plain)).is_empty());
    }

    #[test]
    fn issue_table_shows_the_github_verdict_and_the_check_summary() {
        let row = |github: Option<Value>| {
            let mut row = json!({
                "id": "7c4bb135-e268-4f05-8c7b-a295195ae2db", "title": "Row",
                "repo": { "gitHubRepoFullName": "org/project" }, "gitHubIssueNumber": 7,
            });
            if let Some(github) = github {
                row["github"] = github;
            }
            row
        };
        let label = |github: Option<Value>| github_label(&row(github), true);
        assert_eq!(label(None), "");
        assert_eq!(label(Some(Value::Null)), " [GitHub unavailable]");
        // GitHub's answer that there is no such issue is not a failure.
        let mut gone = row(Some(Value::Null));
        gone["github_missing"] = json!(true);
        assert_eq!(github_label(&gone, true), " [GitHub: not found]");
        assert_eq!(
            label(Some(github("open", &[], vec![]))),
            " [GitHub: available]"
        );
        assert_eq!(
            label(Some(github(
                "open",
                &[],
                vec![pull(12, "open", false, Some(true))]
            ))),
            " [GitHub: taken: open PR #12]"
        );
        assert_eq!(
            label(Some(github(
                "open",
                &[],
                vec![pull(12, "open", false, None)]
            ))),
            " [GitHub: taken: open PR #12 mentions this issue]"
        );
        assert_eq!(
            label(Some(github("open", &["al"], vec![]))),
            " [GitHub: taken: assigned to al]"
        );
        assert_eq!(
            label(Some(github("closed", &[], vec![]))),
            " [GitHub: taken: closed]"
        );
        // An open pull request elsewhere that may or may not close the
        // issue, as a check without a token sees it: no verdict to show.
        let mut outside = pull(7, "open", false, None);
        outside.url = "https://github.com/else/where/pull/7".into();
        let unsettled = github("open", &[], vec![outside]);
        assert_eq!(unsettled["available"], Value::Null);
        assert_eq!(
            label(Some(unsettled.clone())),
            " [GitHub: unknown: open PR else/where#7 may close this issue]"
        );
        // A check that did not complete keeps its facts without a verdict.
        let mut incomplete = github("open", &["al"], vec![]);
        incomplete["available"] = Value::Null;
        incomplete["taken_by"] = Value::Null;
        assert_eq!(label(Some(incomplete)), " [GitHub: unknown (see warnings)]");
        assert_eq!(
            label(Some(
                json!({"state": "open", "assignees": [], "linked_prs": ["u"]})
            )),
            " [GitHub: open, 0 assignee(s), 1 PR(s)]"
        );

        let mut report = Report::new(
            View::Issues { weighted: false },
            json!([row(Some(github("open", &[], vec![])))]),
            None,
        );
        report.page = Some(Page::new(1, 20, 1));
        report.meta.github_check = Some(GitHubCheck {
            filtered: true,
            scope: CheckScope::Matching,
            issues: 10,
            verified: 7,
            taken: 6,
            taken_by: TakenCounts {
                closed: 1,
                assignee: 2,
                closing_pr: 2,
                referencing_pr: 1,
            },
            removed: 6,
            missing: 1,
            unverified: 1,
            unchecked: 1,
            ..GitHubCheck::default()
        });
        let output = rendered(&report);
        let lines: Vec<_> = output.lines().collect();
        assert!(lines[1].ends_with(" Row [GitHub: available]"), "{output}");
        assert_eq!(lines[2], "Page 1 of 1 · 1 of 1 issue(s)");
        assert_eq!(
            lines[3],
            "GitHub: 7 of 10 matching issue(s) checked · 6 taken and left out (2 open PR, 1 PR mention, 2 assigned, 1 closed) · 1 not found on GitHub and left out · 1 could not be checked and left out · 1 not checked yet (use --all or --group-by repo to check every match)"
        );

        // Annotating keeps every row, and a rollup carries the same summary.
        let mut rollup = Report::new(
            View::RepoRollup { issues: 3 },
            json!([{ "repo": "org/project", "issues": 3, "points": 300, "weighted_points": 300 }]),
            None,
        );
        rollup.page = Some(Page::new(1, 1, 1));
        rollup.meta.github_check = Some(GitHubCheck {
            filtered: true,
            scope: CheckScope::Matching,
            issues: 3,
            verified: 3,
            ..GitHubCheck::default()
        });
        assert!(rendered(&rollup)
            .ends_with("\nGitHub: 3 of 3 matching issue(s) checked · none taken\n"));
        let annotated = GitHubCheck {
            issues: 2,
            verified: 1,
            taken: 1,
            taken_by: TakenCounts {
                closed: 1,
                ..TakenCounts::default()
            },
            unverified: 1,
            ..GitHubCheck::default()
        };
        report.meta.github_check = Some(annotated.clone());
        assert!(rendered(&report).ends_with(
            "\nGitHub: 1 of 2 listed issue(s) checked · 1 taken (1 closed) · 1 could not be checked\n"
        ));
        // New issues GitHub could not check are held back for the next run.
        report.meta.github_check = Some(GitHubCheck {
            filtered: true,
            scope: CheckScope::New,
            removed: 1,
            ..annotated
        });
        assert!(rendered(&report).ends_with(
            "\nGitHub: 1 of 2 new issue(s) checked · 1 taken and left out (1 closed) · 1 could not be checked and wait for the next run\n"
        ));
    }

    #[test]
    fn watch_changes_and_history_describe_github_in_words() {
        let id = "7c4bb135-e268-4f05-8c7b-a295195ae2db";
        let before = github("open", &[], vec![]);
        let after = github("open", &["al"], vec![pull(12, "open", false, Some(true))]);
        let change = json!({
            "issue_id": id, "taken_at": "2026-12-10T08:00:00Z",
            "type": "github_changed", "from": before, "to": after,
        });
        let words = "open; no assignee; no PR; available on GitHub → open; assigned to al; PR org/project#12 open, closes this issue; taken: assigned to al";
        let changes = rendered(&Report::new(View::Changes, json!([change]), None));
        assert_eq!(
            changes,
            format!("2026-12-10T08:00:00Z  {id}  github changed  {words}\n")
        );
        // Other changes keep their plain cells.
        let applications = json!({
            "issue_id": id, "taken_at": "2026-12-10T08:00:00Z",
            "type": "applications_changed", "from": 0, "to": 2,
        });
        assert!(
            rendered(&Report::new(View::Changes, json!([applications]), None))
                .ends_with("applications changed  0 → 2\n")
        );

        let history = rendered(&Report::new(
            View::History,
            json!([{
                "issue_id": id, "taken_at": "2026-12-10T08:00:00Z",
                "snapshot": { "present": true, "state": "open", "github": after, "github_as_of": "2026-12-10T08:00:00Z" },
                "changes": [change],
            }]),
            None,
        ));
        let lines: Vec<_> = history.lines().collect();
        assert_eq!(lines.len(), 2, "{history}");
        assert!(
            lines[0].contains(r#""github":"open; assigned to al; PR org/project#12 open, closes this issue; taken: assigned to al""#),
            "{history}"
        );
        assert!(lines[0].contains(r#""present":true"#), "{history}");
        assert!(lines[1].ends_with(words), "{history}");
        for raw in ["linked_prs", "taken_by", "\"prs\""] {
            assert!(
                !history.contains(raw) && !changes.contains(raw),
                "{raw}: {history}"
            );
        }
        // Snapshots without a GitHub check, and old records, still print.
        assert_eq!(
            snapshot_cell(&json!({"present": true, "github": null})),
            r#"{"github":null,"present":true}"#
        );
        assert_eq!(
            github_summary(&json!({"state": "open", "assignees": [], "linked_prs": ["u"]})),
            "open; no assignee; PR u"
        );
        assert_eq!(github_summary(&Value::Null), "-");
        // A busy issue's summary says that its list may not be complete.
        let busy = |prs: Vec<GhPr>| {
            let mut github = github("open", &["al"], prs);
            github["truncated"] = json!(true);
            github_summary(&github)
        };
        assert_eq!(
            busy(vec![]),
            concat!(
                "open; assigned to al; no PR found (incomplete PR history ",
                "(up to 100 timeline events and 25 closing PRs)); taken: assigned to al"
            )
        );
        assert_eq!(
            busy(vec![pull(9, "merged", false, Some(false))]),
            concat!(
                "open; assigned to al; PR org/project#9 merged (incomplete PR history ",
                "(up to 100 timeline events and 25 closing PRs)); taken: assigned to al"
            )
        );
    }

    #[test]
    fn plan_states_the_github_requests_next_to_the_wave_ones() {
        let plan = |github: Value, wave: u64| {
            json!({
                "max_requests": 50,
                "next_run": { "requests": wave, "bound": "exact", "github": github },
            })
        };
        let cost =
            |requests: Value, bound: &str, issues: Value, cached: u64, authenticated: bool| {
                json!({
                    "requests": requests, "bound": bound, "issues": issues, "cached": cached,
                    "authenticated": authenticated, "batch_size": 100,
                })
            };
        assert_eq!(github_cost(&json!({ "next_run": { "requests": 1 } })), None);
        assert_eq!(
            github_cost(&plan(cost(json!(1), "at_most", json!(39), 0, true), 1)).as_deref(),
            Some(
                "at most 1 request (39 issues to check, 0 of them cached; 100 issues per request)"
            )
        );
        assert_eq!(
            github_cost(&plan(cost(json!(0), "exact", json!(39), 39, true), 0)).as_deref(),
            Some("0 requests (39 issues to check, 39 of them cached; 100 issues per request)")
        );
        assert_eq!(
            github_cost(&plan(cost(json!(78), "about", json!(39), 0, false), 1)).as_deref(),
            Some("~78 requests (39 issues to check, 0 of them cached; no GitHub token: about 2 requests per issue); the estimated total including Wave requests exceeds the request budget: rerun to continue, or use --max-requests 80")
        );
        assert_eq!(
            github_cost(&plan(cost(Value::Null, "unknown", Value::Null, 0, true), 3)).as_deref(),
            Some("unknown (the matching issues are not cached yet; 100 issues per request)")
        );
        let report = Report::new(
            View::Plan {
                paged_verify: false,
            },
            plan(cost(json!(24), "about", json!(2400), 12, true), 2),
            None,
        );
        assert!(rendered(&report).contains(
            "\nGitHub check: ~24 requests (2400 issues to check, 12 of them cached; 100 issues per request)\n"
        ));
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
    fn plan_says_when_a_first_full_sync_raises_its_own_budget() {
        let plan = json!({
            "mode": "scoped_sync", "estimated_requests": 160, "max_requests": 50,
            "next_run": { "requests": 160, "bound": "about", "program": 0, "repo_lookup": 0, "probe": 0, "pages": 160 },
            "auto_max_requests": 170,
        });
        assert_eq!(
            next_run("full", &plan),
            "~160 requests (160 pages; full sync); more than the request budget, so the run raises it to 170 (--max-requests caps it)"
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

    #[test]
    fn applicants_and_wave_drift_show_on_rows_issue_details_and_footers() {
        use wave_core::applications::GhApplications;

        let applied = |count: u64, truncated: bool| {
            let status = GhIssueStatus {
                applications: Some(Box::new(GhApplications {
                    count,
                    applicants: ["alice", "bob"][..count as usize]
                        .iter()
                        .map(|login| (*login).to_owned())
                        .collect(),
                    first_at: None,
                    latest_at: (count > 0).then(|| "2026-12-16T07:00:00Z".parse().unwrap()),
                    truncated,
                })),
                ..GhIssueStatus::new("org/project", "open", [], [])
            };
            serde_json::to_value(status).unwrap()
        };
        let row = |github: Value| {
            json!({
                "id": "a", "title": "Row", "points": 10, "pendingApplicationsCount": 0,
                "repo": { "gitHubRepoFullName": "org/project" }, "gitHubIssueNumber": 7,
                "github": github, "github_as_of": "2026-12-16T08:00:00Z",
                "github_drift": ["applications"],
            })
        };
        assert_eq!(
            github_label(&row(applied(2, false)), true),
            " [GitHub: available · 2 applicants]"
        );
        assert_eq!(
            github_label(&row(applied(1, false)), true),
            " [GitHub: available · 1 applicant]"
        );
        assert_eq!(
            github_label(&row(applied(0, false)), true),
            " [GitHub: available]"
        );
        assert_eq!(
            github_summary(&applied(2, false)),
            "open; no assignee; no PR; 2 applicants; available on GitHub"
        );

        let show = |github: Value| {
            let mut data = row(github);
            data["title"] = json!("Fix it");
            rendered(&Report::new(View::Issue { body: false }, data, None))
        };
        assert_eq!(
            github_part(&show(applied(2, true))),
            [
                "GitHub: available on GitHub",
                "GitHub state: open",
                "GitHub assignees: none",
                "GitHub applicants: alice, bob (latest 2026-12-16T07:00:00Z) (incomplete history, up to 20 recent comments via GraphQL)",
                "GitHub PRs: none",
                "GitHub disagrees with Wave: applicants on GitHub, none pending on Wave",
                "GitHub as of: 2026-12-16T08:00:00Z",
            ]
        );
        assert!(github_part(&show(applied(0, false))).contains(&"GitHub applicants: none"));
        // A status that did not read the comments says nothing about them.
        assert!(!show(github("open", &[], vec![])).contains("GitHub applicants"));

        let mut report = Report::new(
            View::Issues { weighted: false },
            json!([row(applied(2, false))]),
            None,
        );
        report.page = Some(Page::new(1, 20, 1));
        let mut check = GitHubCheck {
            issues: 3,
            verified: 3,
            ..GitHubCheck::default()
        };
        check.count_drift(&[Drift::Applications]);
        check.count_drift(&[Drift::Assignee, Drift::Pr]);
        check.count_drift(&[]);
        assert_eq!(check.drift, 2);
        report.meta.github_check = Some(check);
        assert!(rendered(&report).ends_with(
            "\nGitHub: 3 of 3 listed issue(s) checked · none taken · 2 out of date on Wave (1 assigned, 1 open PR, 1 with applicants)\n"
        ));
    }
}
