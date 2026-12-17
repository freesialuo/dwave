//! `dwave applied`, `issues --exclude-applied`, and `watch list --applied`:
//! the issues the user applied to, found on GitHub (see
//! [`wave_core::applied`]).

use std::collections::BTreeSet;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use wave_core::{
    applied::{
        cached_comment_check, limit_warnings, parse_since, status, summarize, validate_login,
        Application, AppliedClient, AppliedList, CommentCheck, Window, COMMENT_BATCH,
    },
    config::parse_duration,
    engine::{Freshness, WaveLookup},
    filter::{Bound, Filter},
    github::issue_reference,
};

use crate::{
    active_wave,
    args::{AppliedArgs, WaveSelector},
    issue_id,
    render::{Report, View},
    to_json, usage, wave_time, App,
};

/// The applications an `issues --exclude-applied` run leaves out.
pub(crate) struct Exclusion {
    login: String,
    list: AppliedList,
    /// Applications by lower-case `owner/name` and number: search hits,
    /// less those whose comments were read and hold no application of the
    /// user's.
    keys: BTreeSet<(String, u64)>,
    /// Rows left out because the search lists them.
    excluded: u64,
    /// Listed rows left out because their comments show an application
    /// that search had not indexed yet.
    confirmed: u64,
    /// Listed rows whose comments could not be read.
    unconfirmed: u64,
    /// Search hits whose cached read found no application but was too old
    /// to trust (older than `github_ttl`, or `--fresh`), and that were read
    /// again this run.
    rechecked: u64,
    /// Search hits left out as applications because their only read that
    /// found no application was too old to trust and was not repeated:
    /// offline, with `--group-by`, or when the budget ran out.
    assumed: u64,
    /// Search hits whose read that found no application is too old to
    /// trust, before any recheck.
    stale: u64,
    /// Search hits read again this run that still hold no application:
    /// settled, so the listed rows' comments are not read twice.
    reread: BTreeSet<(String, u64)>,
}

impl Exclusion {
    fn key(repo: &str, number: u64) -> (String, u64) {
        (repo.to_ascii_lowercase(), number)
    }

    fn contains(&self, issue: &Value) -> bool {
        issue_reference(issue)
            .is_some_and(|(repo, number)| self.keys.contains(&Self::key(&repo, number)))
    }

    /// The applications a listing with `filter` could drop: the rows a
    /// page reads past its end so that it still fills.
    pub(crate) fn lookahead(&self, filter: &Filter) -> u64 {
        self.relevant(filter).count() as u64
    }

    fn relevant<'a>(&'a self, filter: &'a Filter) -> impl Iterator<Item = &'a Application> {
        self.list.applications.iter().filter(move |app| {
            self.keys.contains(&Self::key(&app.repo, app.number))
                && (filter.repos.is_empty()
                    || filter
                        .repos
                        .iter()
                        .any(|repo| repo.eq_ignore_ascii_case(&app.repo)))
                && filter
                    .state
                    .as_deref()
                    .is_none_or(|state| state.eq_ignore_ascii_case(&app.state))
        })
    }

    /// Leaves out the rows the search lists. Returns the rest and the Wave
    /// ids left out.
    pub(crate) fn exclude(&mut self, issues: Vec<Value>) -> (Vec<Value>, Vec<String>) {
        let mut ids = Vec::new();
        let kept = issues
            .into_iter()
            .filter(|issue| {
                let applied = self.contains(issue);
                if applied {
                    ids.extend(issue["id"].as_str().map(str::to_owned));
                }
                !applied
            })
            .collect();
        self.excluded += ids.len() as u64;
        (kept, ids)
    }

    /// Whether applications that a listing with `filter` could include
    /// were not among the `seen` rows it read.
    pub(crate) fn unseen(&self, filter: &Filter) -> bool {
        self.lookahead(filter) > self.excluded
    }

    pub(crate) fn warnings(&mut self) -> (Vec<String>, bool) {
        (std::mem::take(&mut self.list.warnings), self.list.partial)
    }

    /// Listed rows whose comments could not be read, so they may be
    /// applications.
    pub(crate) fn unconfirmed(&self) -> u64 {
        self.unconfirmed
    }

    /// Search hits whose read that found no application is too old to
    /// trust: a run that reads comments reads theirs again.
    pub(crate) fn stale(&self) -> u64 {
        self.stale
    }

    /// `meta.applied_check`.
    pub(crate) fn meta(&self) -> Value {
        json!({
            "login": self.login,
            "applications": self.keys.len(),
            "excluded": self.excluded,
            "confirmed": self.confirmed,
            "unconfirmed": self.unconfirmed,
            "rechecked": self.rechecked,
            "assumed_applied": self.assumed,
            "as_of": self.list.as_of,
            "complete": self.list.complete,
        })
    }
}

impl App<'_> {
    fn applied_client(&self) -> Result<AppliedClient> {
        let gateway = std::sync::Arc::clone(&self.gateway);
        let ttl = parse_duration(&self.config.github_ttl)?;
        Ok(match &self.github_token {
            Some(token) => AppliedClient::with_token(gateway, ttl, token.clone()),
            None => AppliedClient::new(gateway, ttl),
        })
    }

    /// `dwave applied`.
    pub(crate) fn applied(&mut self, program: &str, args: &AppliedArgs) -> Result<Report> {
        if let Some(user) = &args.user {
            validate_login(user).map_err(usage)?;
        }
        let mut warnings = Vec::new();
        let mut partial = false;
        let window = match (args.wave, &args.since) {
            (Some(wave), _) => {
                Some(self.wave_window(program, wave, &mut warnings, &mut partial)?)
            }
            (None, Some(since)) => Some(Window {
                since: parse_since(since, self.now).map_err(usage)?,
                until: None,
            }),
            (None, None) => None,
        };
        let client = self.applied_client()?;
        let login = client.login(
            &self.store,
            args.user.as_deref(),
            true,
            self.freshness,
            self.now,
        )?;
        let list = client.applications(&self.store, &login, self.freshness, self.now)?;
        warnings.extend(list.warnings.iter().cloned());
        partial |= list.partial;
        // Reading the comments dates each application and drops issues
        // where the user only commented while someone else applied.
        let references: Vec<_> = list
            .applications
            .iter()
            .map(|app| (app.repo.clone(), app.number))
            .collect();
        let batch = client.comments(&self.store, &login, &references, self.freshness, self.now)?;
        warnings.extend(batch.warnings);
        partial |= batch.partial;
        let mut kept = Vec::new();
        let mut undated = 0;
        for (app, check) in list.applications.iter().zip(batch.results) {
            let mut app = app.clone();
            match check {
                CommentCheck::Applied(at) => app.applied_at = Some(at),
                CommentCheck::NotApplied => continue,
                CommentCheck::Unknown => {}
            }
            if let Some(window) = &window {
                match window.contains(&app) {
                    Some(false) => continue,
                    Some(true) => {}
                    None => undated += 1,
                }
            }
            kept.push(app);
        }
        // The Wave issue of each application: cached, or looked up by
        // repository within the budget.
        let references: Vec<_> = kept
            .iter()
            .map(|app| (app.repo.clone(), app.number))
            .collect();
        let freshness = self.freshness;
        let lookup = self
            .engine()
            .issues_by_github(program, &references, freshness)?;
        warnings.extend(lookup.warnings);
        let mut counts = WaveLookupCounts::default();
        let mut rows = Vec::new();
        for (app, (how, wave)) in kept.into_iter().zip(lookup.results) {
            counts.add(how, &app);
            let wave_assignee = wave.as_ref().and_then(wave_assignee);
            let state = status(&app, &login, wave_assignee.as_deref());
            let mut record = to_json(&app)?;
            record["org"] = json!(app.org());
            record["status"] = to_json(state)?;
            record["wave_id"] = wave
                .as_ref()
                .map_or(Value::Null, |issue| issue["id"].clone());
            record["points"] = wave
                .as_ref()
                .map_or(Value::Null, |issue| issue["points"].clone());
            record["wave_lookup"] = to_json(how)?;
            rows.push((app, state, record));
        }
        partial |= counts.skipped_budget + counts.error > 0;
        warnings.extend(counts.warnings());
        if undated > 0 {
            warnings.push(format!(
                "{undated} application(s) are counted in the window without a known date, because their comments could not be read"
            ));
        }
        rows.sort_by(|(left, ..), (right, ..)| {
            right
                .applied_at
                .is_some()
                .cmp(&left.applied_at.is_some())
                .then_with(|| right.applied_at.cmp(&left.applied_at))
                .then_with(|| right.updated_at.cmp(&left.updated_at))
                .then_with(|| {
                    left.repo
                        .to_ascii_lowercase()
                        .cmp(&right.repo.to_ascii_lowercase())
                })
                .then_with(|| left.number.cmp(&right.number))
        });
        let summary = summarize(
            &login,
            rows.iter().map(|(app, state, _)| (app.org(), *state)),
        );
        warnings.extend(limit_warnings(&summary, window.is_some()));
        let mut summary = to_json(&summary)?;
        summary["window"] = to_json(window)?;
        summary["wave_lookup"] = counts.meta();
        let records = rows.into_iter().map(|(.., record)| record).collect();
        let mut report =
            Report::new(View::Applied, Value::Array(records), list.as_of).program(program);
        report.meta.applications = Some(summary);
        report.meta.warnings = warnings;
        report.meta.partial = partial;
        Ok(report)
    }

    /// The start and end of the selected wave, from the program's schedule.
    fn wave_window(
        &mut self,
        program: &str,
        wave: WaveSelector,
        warnings: &mut Vec<String>,
        partial: &mut bool,
    ) -> Result<Window> {
        let freshness = self.freshness;
        let now = self.now;
        let mut engine = self.engine();
        let resolved = engine.program(program, freshness)?;
        let id = issue_id(&resolved.data).context("program response missing its ID")?;
        let waves = engine.waves(id, freshness)?;
        warnings.extend(resolved.warnings);
        warnings.extend(waves.warnings);
        *partial |= resolved.partial || waves.partial;
        let selected = match wave {
            WaveSelector::Current => waves
                .data
                .iter()
                .find(|wave| active_wave(wave, now))
                .ok_or_else(|| usage(anyhow!("no wave is active now; see `dwave waves`")))?,
            WaveSelector::Number(number) => waves
                .data
                .iter()
                .find(|wave| wave["waveNumber"] == number)
                .ok_or_else(|| {
                    usage(anyhow!(
                        "wave {number} is not in the program's schedule; see `dwave waves`"
                    ))
                })?,
        };
        Ok(Window {
            since: wave_time(&selected["startDate"]).context("the wave has no start date")?,
            until: wave_time(&selected["endDate"]),
        })
    }

    /// The applications `issues --exclude-applied` leaves out. With
    /// `freshness` offline it reads the cache only. A search hit whose
    /// comments were read and hold no application of the user's is an
    /// issue they only commented on, while that read is recent (see
    /// [`AppliedClient::trusts_negative`]). An older read is repeated when
    /// `recheck` allows (not for `--group-by`), within the budget; where it
    /// is not, the search hit counts as an application.
    pub(crate) fn exclusion(&self, freshness: Freshness, recheck: bool) -> Result<Exclusion> {
        let client = self.applied_client()?;
        let login = client
            .login(&self.store, None, false, freshness, self.now)
            .map_err(|error| {
                anyhow!("--exclude-applied needs the GitHub login of your token: {error:#}")
            })?;
        let mut list = client.applications(&self.store, &login, freshness, self.now)?;
        let mut keys = BTreeSet::new();
        let mut stale = Vec::new();
        for app in &list.applications {
            match cached_comment_check(&self.store, &login, &app.repo, app.number)? {
                // Only commented on, by a read recent enough to trust.
                Some((CommentCheck::NotApplied, at))
                    if client.trusts_negative(at, self.freshness, self.now) => {}
                // Settled below: read again, or counted as applied.
                Some((CommentCheck::NotApplied, _)) => stale.push((app.repo.clone(), app.number)),
                _ => {
                    keys.insert(Exclusion::key(&app.repo, app.number));
                }
            }
        }
        let mut exclusion = Exclusion {
            login,
            list: AppliedList::default(),
            keys,
            excluded: 0,
            confirmed: 0,
            unconfirmed: 0,
            rechecked: 0,
            assumed: 0,
            stale: stale.len() as u64,
            reread: BTreeSet::new(),
        };
        let checks = if recheck && freshness != Freshness::Offline && !stale.is_empty() {
            let batch =
                client.comments(&self.store, &exclusion.login, &stale, freshness, self.now)?;
            list.warnings.extend(batch.warnings);
            list.partial |= batch.partial;
            batch.results
        } else {
            vec![CommentCheck::Unknown; stale.len()]
        };
        for ((repo, number), check) in stale.into_iter().zip(checks) {
            match check {
                CommentCheck::NotApplied => {
                    exclusion.rechecked += 1;
                    exclusion.reread.insert(Exclusion::key(&repo, number));
                }
                CommentCheck::Applied(_) => {
                    exclusion.rechecked += 1;
                    exclusion.keys.insert(Exclusion::key(&repo, number));
                }
                CommentCheck::Unknown => {
                    exclusion.assumed += 1;
                    exclusion.keys.insert(Exclusion::key(&repo, number));
                }
            }
        }
        if exclusion.assumed > 0 {
            let why = if freshness == Freshness::Offline {
                "offline mode cannot read them again"
            } else if !recheck {
                "--group-by reads no comments"
            } else {
                "they could not be read again (see the other warnings)"
            };
            list.warnings.push(format!(
                "{} issue(s) GitHub search lists as applied to are left out as applications, although your comments there once showed no application: that read is older than github_ttl (or --fresh was given) and {why}; rerun online without --group-by to check them again",
                exclusion.assumed
            ));
        }
        exclusion.list = list;
        Ok(exclusion)
    }

    /// Reads the comments of the listed issues the search did not list,
    /// and leaves out the ones the user applied to: search lags behind new
    /// comments. A `--github` check already read the last comments of each
    /// issue (`github.applications`); where that settles it, no request is
    /// made. Bounded by the rows given and the request budget.
    pub(crate) fn confirm_listed(
        &self,
        exclusion: &mut Exclusion,
        issues: Vec<Value>,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<Value>> {
        let mut issues = issues;
        issues.retain(|issue| match checked_applicant(issue, &exclusion.login) {
            Some(true) => {
                exclusion.confirmed += 1;
                if let Some((repo, number)) = issue_reference(issue) {
                    exclusion.keys.insert(Exclusion::key(&repo, number));
                }
                false
            }
            _ => true,
        });
        let settled: Vec<bool> = issues
            .iter()
            .map(|issue| {
                checked_applicant(issue, &exclusion.login) == Some(false)
                    || issue_reference(issue).is_some_and(|(repo, number)| {
                        exclusion.reread.contains(&Exclusion::key(&repo, number))
                    })
            })
            .collect();
        let references: Vec<_> = issues
            .iter()
            .zip(&settled)
            .filter(|(_, settled)| !**settled)
            .filter_map(|(issue, _)| issue_reference(issue))
            .collect();
        if references.is_empty() {
            Self::warn_confirmed(exclusion, warnings);
            return Ok(issues);
        }
        let client = self.applied_client()?;
        let batch = client.comments(
            &self.store,
            &exclusion.login,
            &references,
            self.freshness,
            self.now,
        )?;
        warnings.extend(batch.warnings);
        let mut checks = references.into_iter().zip(batch.results);
        let mut kept = Vec::with_capacity(issues.len());
        for (issue, settled) in issues.into_iter().zip(settled) {
            if settled || issue_reference(&issue).is_none() {
                kept.push(issue);
                continue;
            }
            let ((repo, number), check) = checks.next().expect("one check per reference");
            match check {
                CommentCheck::Applied(_) => {
                    exclusion.confirmed += 1;
                    exclusion.keys.insert(Exclusion::key(&repo, number));
                }
                CommentCheck::NotApplied => kept.push(issue),
                CommentCheck::Unknown => {
                    exclusion.unconfirmed += 1;
                    kept.push(issue);
                }
            }
        }
        Self::warn_confirmed(exclusion, warnings);
        if exclusion.unconfirmed > 0 {
            warnings.push(format!(
                "{} listed issue(s) could not be checked for an application made in the last few minutes (GitHub search lags behind new comments); see the other warnings",
                exclusion.unconfirmed
            ));
        }
        Ok(kept)
    }

    fn warn_confirmed(exclusion: &Exclusion, warnings: &mut Vec<String>) {
        if exclusion.confirmed > 0 {
            warnings.push(format!(
                "{} listed issue(s) were left out because their comments show your application, which GitHub search had not indexed yet; the page holds fewer rows",
                exclusion.confirmed
            ));
        }
    }

    /// Adds what `--exclude-applied` would spend to an explained plan:
    /// `rows` is how many listed issues the run reads comments of (`None`
    /// when unknown), and `recheck` how many search hits it reads again
    /// because their read that found no application is too old. Makes no
    /// request.
    pub(crate) fn explain_applied(
        &self,
        report: &mut Report,
        rows: Option<u64>,
        recheck: u64,
    ) -> Result<()> {
        let client = self.applied_client()?;
        let search = client.search_cost(&self.store, None, self.freshness, self.now)?;
        let offline = self.freshness == Freshness::Offline;
        let comments = if offline {
            Some(0)
        } else if search.authenticated {
            rows.map(|rows| {
                rows.div_ceil(COMMENT_BATCH as u64) + recheck.div_ceil(COMMENT_BATCH as u64)
            })
        } else {
            rows.map(|rows| rows + recheck)
        };
        let requests = match (search.search, comments) {
            (Some(search_pages), Some(comments)) => Some(search.identity + search_pages + comments),
            _ => None,
        };
        let bound = match (requests, search.search) {
            (None, _) => Bound::Unknown,
            (Some(0), _) => Bound::Exact,
            (Some(_), Some(_)) if comments == Some(0) && search.cached => Bound::Exact,
            _ => Bound::AtMost,
        };
        let cost = json!({
            "requests": requests,
            "bound": bound,
            "identity": search.identity,
            "search": search.search,
            "comments": comments,
            "cached": search.cached,
            "authenticated": search.authenticated,
            "login_known": search.login_known,
        });
        match report
            .data
            .get_mut("next_run")
            .filter(|next| next.is_object())
        {
            Some(next) => next["applied"] = cost,
            None => report.data["applied"] = cost,
        }
        Ok(())
    }

    /// `watch list --applied`: marks each watched issue with `applied`
    /// (`true`, `false`, or `null` when unknown), `applied_at`, and
    /// `applied_basis`, what settled it.
    pub(crate) fn watch_applied(
        &self,
        entries: &mut Value,
        warnings: &mut Vec<String>,
        partial: &mut bool,
    ) -> Result<()> {
        let Some(rows) = entries.as_array_mut() else {
            return Ok(());
        };
        let client = self.applied_client()?;
        let login = client.login(&self.store, None, false, self.freshness, self.now)?;
        let list = client.applications(&self.store, &login, self.freshness, self.now)?;
        warnings.extend(list.warnings.iter().cloned());
        *partial |= list.partial;
        let mut references = Vec::new();
        for row in rows.iter() {
            let id = row["issue_id"].as_str().unwrap_or_default();
            references.push(self.store.cached_github_reference(id)?);
        }
        let known: Vec<_> = references.iter().flatten().cloned().collect();
        let batch = client.comments(&self.store, &login, &known, self.freshness, self.now)?;
        warnings.extend(batch.warnings);
        *partial |= batch.partial;
        let mut checks = batch.results.into_iter();
        let mut unreferenced = Vec::new();
        for (row, reference) in rows.iter_mut().zip(references) {
            // What settled the mark: the issue's comments, the search
            // alone, nothing, or no GitHub reference to look for.
            let (applied, at, basis) = match reference {
                None => {
                    unreferenced.extend(row["issue_id"].as_str().map(str::to_owned));
                    (Value::Null, None, "no_github_reference")
                }
                Some((repo, number)) => match checks.next().unwrap_or(CommentCheck::Unknown) {
                    CommentCheck::Applied(at) => (json!(true), Some(at), "comments"),
                    CommentCheck::NotApplied => (json!(false), None, "comments"),
                    CommentCheck::Unknown if list.contains(&repo, number) => {
                        (json!(true), None, "search")
                    }
                    CommentCheck::Unknown => (Value::Null, None, "unknown"),
                },
            };
            row["applied"] = applied;
            row["applied_at"] = to_json(at)?;
            row["applied_basis"] = json!(basis);
        }
        if let Some(example) = unreferenced.first() {
            *partial = true;
            warnings.push(format!(
                "{} watched issue(s) have no cached GitHub reference, so whether you applied is unknown (applied: null, applied_basis: no_github_reference); run `dwave issue show {example}` to cache the Wave issue, then list again",
                unreferenced.len()
            ));
        }
        Ok(())
    }
}

/// How the Wave issues of `dwave applied`'s rows were found.
#[derive(Default)]
struct WaveLookupCounts {
    cached: u64,
    fetched: u64,
    not_in_wave: u64,
    skipped_offline: u64,
    skipped_budget: u64,
    error: u64,
    /// A row without Wave details, for the command that fills it.
    example: Option<String>,
}

impl WaveLookupCounts {
    fn add(&mut self, how: WaveLookup, app: &Application) {
        let count = match how {
            WaveLookup::Cached => &mut self.cached,
            WaveLookup::Fetched => &mut self.fetched,
            WaveLookup::NotInWave => &mut self.not_in_wave,
            WaveLookup::SkippedOffline => &mut self.skipped_offline,
            WaveLookup::SkippedBudget => &mut self.skipped_budget,
            WaveLookup::Error => &mut self.error,
        };
        *count += 1;
        if matches!(
            how,
            WaveLookup::SkippedOffline | WaveLookup::SkippedBudget | WaveLookup::Error
        ) && self.example.is_none()
        {
            self.example = Some(format!("{}#{}", app.repo, app.number));
        }
    }

    /// `meta.applications.wave_lookup`.
    fn meta(&self) -> Value {
        json!({
            "cached": self.cached,
            "fetched": self.fetched,
            "not_in_wave": self.not_in_wave,
            "skipped_offline": self.skipped_offline,
            "skipped_budget": self.skipped_budget,
            "error": self.error,
        })
    }

    /// Why rows have no Wave details, and what fills them.
    fn warnings(&self) -> Vec<String> {
        let example = self.example.as_deref().unwrap_or("OWNER/REPO#N");
        let mut warnings = Vec::new();
        if self.skipped_offline > 0 {
            warnings.push(format!(
                "{} application(s) have no Wave ID or points (wave_lookup: skipped_offline): their Wave issues are not cached and --offline makes no requests; rerun without --offline (about 1 Wave request per repository, then cached), or run `dwave issue show {example}`",
                self.skipped_offline
            ));
        }
        if self.skipped_budget > 0 {
            warnings.push(format!(
                "{} application(s) have no Wave ID or points (wave_lookup: skipped_budget): the request budget ran out before their Wave issues were looked up; rerun, or raise --max-requests (issues found stay cached), or run `dwave issue show {example}`",
                self.skipped_budget
            ));
        }
        if self.error > 0 {
            warnings.push(format!(
                "{} application(s) have no Wave ID or points (wave_lookup: error): the Wave lookup failed (see the other warnings); rerun, or run `dwave issue show {example}`",
                self.error
            ));
        }
        warnings
    }
}

/// What a `--github` check attached to the row says about `login`'s
/// application: `Some(true)` when they are among the applicants of the
/// comments it read, `Some(false)` when every comment was read and they are
/// not, and `None` when it read none or only the most recent ones.
fn checked_applicant(issue: &Value, login: &str) -> Option<bool> {
    let applications = issue["github"].get("applications")?;
    let applicants = applications["applicants"].as_array()?;
    if applicants.iter().any(|applicant| {
        applicant
            .as_str()
            .is_some_and(|a| a.eq_ignore_ascii_case(login))
    }) {
        return Some(true);
    }
    (applications["truncated"].as_bool() != Some(true)).then_some(false)
}

/// The GitHub login Wave shows as the issue's assigned applicant.
fn wave_assignee(issue: &Value) -> Option<String> {
    let applicant = &issue["assignedApplicant"];
    applicant.as_str().map(str::to_owned).or_else(|| {
        ["gitHubUsername", "githubUsername", "username", "login"]
            .into_iter()
            .find_map(|key| {
                applicant[key]
                    .as_str()
                    .or_else(|| applicant["user"][key].as_str())
                    .map(str::to_owned)
            })
    })
}
