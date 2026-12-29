use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use reqwest::{header, Url};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::applications::{self, ApplicantWave, Comment, Evidence, GhApplications};
use crate::engine::Freshness;
use crate::filter::{github_issue_number, repo_name};
use crate::gateway::{BudgetExhausted, Gateway, GetRequest, GraphQlRequest, HttpStatus};
use crate::store::Store;

pub mod activity;
mod inspection;
pub mod triage;

const HOST: &str = "api.github.com";

/// Issues checked by one GraphQL request. Each issue asks for at most
/// `ASSIGNEES` + [`CLOSING_PRS`] + [`TIMELINE_EVENTS`] + [`COMMENTS`]
/// nodes, so a full batch stays under 17,000 of GitHub's 500,000 nodes per
/// query and costs about 5 of the 5,000 hourly rate-limit points. A full
/// batch answers in well under GitHub's 10 s query timeout and its response
/// is a few hundred kilobytes (at most a few megabytes, since comment texts
/// are included), below the gateway's 16 MB cap. It is also the size of one
/// Wave listing page.
pub const BATCH_SIZE: usize = 100;
const ASSIGNEES: u32 = 20;
/// Open pull requests come first (`orderByState`), so one that would close
/// the issue is not cut off by older closed ones.
pub const CLOSING_PRS: u32 = 25;
/// The most recent cross-references and manual links, as many as one
/// connection returns. An issue with more is marked
/// [`GhIssueStatus::truncated`], and is only trusted when what was read
/// already shows it as taken.
pub const TIMELINE_EVENTS: u32 = 100;
/// The most recent issue comments read for Drips application comments (see
/// [`crate::applications`]). Their text is needed to recognize one, so the
/// window stays small: an issue with more comments is marked
/// [`GhApplications::truncated`].
pub const COMMENTS: u32 = 20;

const BUDGET_WARNING: &str =
    "request budget reached before GitHub checked every issue; rerun to continue (checked issues stay cached), or raise --max-requests";
/// Added to a status that the cache supplies because the check stopped
/// before it could be read again.
const CACHED_AFTER_STOP: &str =
    "the GitHub check stopped before it refreshed every issue; statuses cached within the TTL answer for the rest (see github_as_of)";
const UNAUTHENTICATED: &str = "GitHub is unauthenticated (60 requests/hour)";
const TOKEN_HINT: &str =
    "without a GitHub token a check typically takes 2 requests per issue; set GITHUB_TOKEN or GH_TOKEN, or run `gh auth login`, to check 100 issues per request (about 100 times cheaper)";

/// A pull request linked to an issue.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GhPr {
    pub url: String,
    /// `open`, `closed`, `merged`, or `unknown`.
    pub state: String,
    #[serde(default)]
    pub draft: bool,
    /// Merging the pull request closes the issue: it names the issue with a
    /// closing keyword or was linked to it by hand. `None` when GitHub did not
    /// say, as on the REST fallback's cross-references.
    #[serde(default)]
    pub closes: Option<bool>,
    /// The pull request means someone is already working on the issue; see
    /// [`GhIssueStatus::available`].
    #[serde(default)]
    pub claims: bool,
}

impl GhPr {
    pub fn new(url: impl Into<String>, state: &str, draft: bool, closes: Option<bool>) -> Self {
        Self {
            url: url.into(),
            state: state.to_ascii_lowercase(),
            draft,
            closes,
            claims: false,
        }
    }

    /// `(owner/repo, number)` of a `https://github.com/owner/repo/pull/N` URL.
    /// The path is read segment by segment: a repository may itself be
    /// named `pull`.
    pub fn reference(&self) -> Option<(&str, u64)> {
        let path = self.url.strip_prefix("https://github.com/")?;
        let path = path.split(['?', '#']).next()?;
        let mut segments = path.split('/');
        let (owner, name) = (segments.next()?, segments.next()?);
        if owner.is_empty() || name.is_empty() || segments.next()? != "pull" {
            return None;
        }
        let number = segments.next()?.parse().ok()?;
        Some((&path[..owner.len() + 1 + name.len()], number))
    }

    /// `#12`, or `owner/repo#12` for a pull request outside `repo`.
    pub fn label(&self, repo: Option<&str>) -> String {
        match self.reference() {
            Some((own, number)) if repo.is_some_and(|repo| repo.eq_ignore_ascii_case(own)) => {
                format!("#{number}")
            }
            Some((other, number)) => format!("{other}#{number}"),
            None => self.url.clone(),
        }
    }

    /// The pull request does not claim the issue as far as GitHub said, but
    /// it might: it is open and GitHub did not say whether it closes the
    /// issue (the REST fallback's cross-references), or its state is unknown.
    fn unsettled(&self) -> bool {
        !self.claims && (self.state == "unknown" || (self.state == "open" && self.closes.is_none()))
    }
}

/// Why GitHub shows an issue as taken, most decisive reason first.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TakenBy {
    /// The issue is not open.
    Closed,
    /// The issue has at least one assignee.
    Assignee,
    /// An open pull request closes the issue when merged.
    ClosingPr,
    /// An open pull request in the issue's repository mentions it.
    ReferencingPr,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GhIssueStatus {
    /// `open` or `closed`.
    pub state: String,
    pub assignees: Vec<String>,
    /// The list 0.3.1 kept, still built from the timeline's link events
    /// alone so that its snapshots compare with new ones: every pull request
    /// that cross-references the issue or is linked to it, whatever its
    /// state or repository, without those that were unlinked since. A pull
    /// request that still mentions the issue after it was unlinked, or that
    /// only GitHub's list of closing pull requests names, is missing here
    /// and present in [`Self::prs`], which is what availability is read from.
    pub linked_prs: Vec<String>,
    /// The pull requests that mention the issue, are linked to it, or close
    /// it, with their states. `None` in records written before pull-request
    /// states were tracked, and in a [`Self::truncated`] record of an issue
    /// that is closed or assigned and whose pull requests could not be read.
    #[serde(default)]
    pub prs: Option<Vec<GhPr>>,
    /// Nobody is working on the issue as far as GitHub shows: it is open,
    /// has no assignee, and no linked pull request claims it. A pull request
    /// claims the issue while it is open (draft or not) and either closes the
    /// issue when merged or sits in the issue's own repository and mentions
    /// it. Closed and merged pull requests, and open ones in other
    /// repositories that only mention the issue, do not.
    ///
    /// `None` when that is not known: in records written before this was
    /// derived, when the check could not be completed, and when nothing
    /// that was read takes the issue but an open pull request might (GitHub
    /// did not say whether it closes the issue) or the record is
    /// [`Self::truncated`]. An unknown is never reported as available.
    #[serde(default)]
    pub available: Option<bool>,
    /// The reason `available` is false.
    #[serde(default)]
    pub taken_by: Option<TakenBy>,
    /// GitHub lists more linked activity than the check read, so
    /// `linked_prs` and `prs` may lack pull requests.
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    /// The Drips application comments on the issue: who applied and when.
    /// They never make an issue taken. `None` when they were not read, as
    /// in records written before they were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applications: Option<Box<GhApplications>>,
    /// The requested wave only. The full history above still drives drift
    /// and watch comparisons. Never trust a projection from an older query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wave_applications: Option<Box<GhApplications>>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl GhIssueStatus {
    /// The requested projection. A missing wave summary must never fall
    /// back to the unscoped count, even when that count is zero.
    pub fn applicant_history(&self, wave: Option<ApplicantWave>) -> Option<&GhApplications> {
        if wave.is_some() {
            self.wave_applications.as_deref()
        } else {
            self.applications.as_deref()
        }
    }

    /// Derives availability for an issue of `repo` (`owner/name`).
    pub fn new(
        repo: &str,
        state: &str,
        assignees: impl IntoIterator<Item = String>,
        prs: impl IntoIterator<Item = GhPr>,
    ) -> Self {
        Self::derive(repo, state, assignees, prs, None, false)
    }

    /// `listed` is [`Self::linked_prs`] when it is not simply every pull
    /// request in `prs`.
    fn derive(
        repo: &str,
        state: &str,
        assignees: impl IntoIterator<Item = String>,
        prs: impl IntoIterator<Item = GhPr>,
        listed: Option<Vec<String>>,
        truncated: bool,
    ) -> Self {
        let state = state.to_ascii_lowercase();
        let assignees: BTreeSet<_> = assignees.into_iter().collect();
        let mut merged: BTreeMap<String, GhPr> = BTreeMap::new();
        for pr in prs {
            match merged.get_mut(&pr.url) {
                Some(known) => {
                    if known.state == "unknown" {
                        known.state.clone_from(&pr.state);
                        known.draft = pr.draft;
                    }
                    known.closes = known.closes.max(pr.closes);
                }
                None => {
                    merged.insert(pr.url.clone(), pr);
                }
            }
        }
        let mut prs: Vec<_> = merged.into_values().collect();
        for pr in &mut prs {
            let same_repo = pr
                .reference()
                .is_some_and(|(own, _)| own.eq_ignore_ascii_case(repo));
            pr.claims = pr.state == "open" && (pr.closes == Some(true) || same_repo);
        }
        let taken_by = if state != "open" {
            Some(TakenBy::Closed)
        } else if !assignees.is_empty() {
            Some(TakenBy::Assignee)
        } else if prs.iter().any(|pr| pr.claims && pr.closes == Some(true)) {
            Some(TakenBy::ClosingPr)
        } else if prs.iter().any(|pr| pr.claims) {
            Some(TakenBy::ReferencingPr)
        } else {
            None
        };
        // Nothing known takes the issue, but a pull request whose effect
        // GitHub did not report might, or older activity that was not read.
        let unknown = truncated || prs.iter().any(GhPr::unsettled);
        let available = match taken_by {
            Some(_) => Some(false),
            None if unknown => None,
            None => Some(true),
        };
        Self {
            state,
            assignees: assignees.into_iter().collect(),
            linked_prs: listed.unwrap_or_else(|| prs.iter().map(|pr| pr.url.clone()).collect()),
            prs: Some(prs),
            available,
            taken_by,
            truncated,
            applications: None,
            wave_applications: None,
        }
    }

    /// Applies the current availability rule to a stored record.
    fn rederived(self, repo: &str) -> Self {
        match self.prs {
            Some(prs) => Self {
                applications: self.applications,
                ..Self::derive(
                    repo,
                    &self.state,
                    self.assignees,
                    prs,
                    Some(self.linked_prs),
                    self.truncated,
                )
            },
            None => self,
        }
    }

    /// Why the facts leave open whether the issue is available, as a
    /// warning about `repo#number`. `None` when they settle it.
    fn doubt(&self, repo: &str, number: u64) -> Option<String> {
        if self.available.is_some() || self.prs.is_none() {
            return None;
        }
        let unsettled = self.prs.iter().flatten().find(|pr| pr.unsettled());
        Some(match unsettled {
            Some(pr) if pr.state == "open" => format!(
                "GitHub does not say without a token whether open PR {} closes {repo}#{number}; set GITHUB_TOKEN or GH_TOKEN, or run `gh auth login`, to find out",
                pr.label(Some(repo))
            ),
            Some(pr) => format!(
                "GitHub did not report the state of PR {}, which is linked to {repo}#{number}",
                pr.label(Some(repo))
            ),
            None => format!(
                "GitHub issue {repo}#{number} has more linked activity than one check reads ({TIMELINE_EVENTS} events); an older pull request may still mention it"
            ),
        })
    }

    /// The open pull request that takes the issue, a closing one first.
    pub fn claiming_pr(&self) -> Option<&GhPr> {
        let claims = || self.prs.iter().flatten().filter(|pr| pr.claims);
        claims()
            .find(|pr| pr.closes == Some(true))
            .or_else(|| claims().next())
    }

    /// One line saying whether the issue can still be picked up, such as
    /// `available on GitHub`, `taken: open PR #12`, or `unknown: open PR
    /// o/r#7 may close this issue`. Pull requests of `repo` are named by
    /// number alone. `None` for records that predate the rule.
    pub fn verdict(&self, repo: Option<&str>) -> Option<String> {
        let open = |pr: &GhPr| {
            let draft = if pr.draft { "draft " } else { "" };
            format!("open {draft}PR {}", pr.label(repo))
        };
        let pr = || self.claiming_pr().map_or_else(String::new, open);
        let Some(available) = self.available else {
            // Records from before 0.3.2 have no pull-request states.
            self.prs.as_ref()?;
            // The facts at hand show no taker, so the doubt is the reason.
            let free =
                self.state == "open" && self.assignees.is_empty() && self.claiming_pr().is_none();
            let unsettled = self.prs.iter().flatten().find(|pr| pr.unsettled());
            return Some(match unsettled.filter(|_| free) {
                Some(pr) if pr.state == "open" => {
                    format!("unknown: {} may close this issue", open(pr))
                }
                Some(pr) => format!("unknown: PR {} may be open", pr.label(repo)),
                None if free && self.truncated => {
                    "unknown: more linked activity than one check reads".into()
                }
                None => "unknown (see warnings)".into(),
            });
        };
        Some(match (available, self.taken_by) {
            (true, _) => "available on GitHub".into(),
            (false, Some(TakenBy::Closed)) => format!("taken: {} on GitHub", self.state),
            (false, Some(TakenBy::Assignee)) => {
                format!("taken: assigned to {}", self.assignees.join(", "))
            }
            (false, Some(TakenBy::ClosingPr)) => format!("taken: {}", pr()),
            (false, Some(TakenBy::ReferencingPr)) => {
                format!("taken: {} mentions this issue", pr())
            }
            (false, None) => "taken".into(),
        })
    }

    /// Whether this observation and a later one, `other`, differ in what
    /// both of them reliably record, so that a difference is a change on
    /// GitHub.
    ///
    /// State and assignees always count. So does [`Self::linked_prs`], the
    /// one list every version writes the same way; records that both carry
    /// [`Self::prs`] are also compared pull request by pull request.
    ///
    /// The lists of a [`Self::truncated`] record hold only the most recent
    /// links and shift as new ones arrive, so they are not compared: what
    /// counts there is the verdict, the pull requests both records hold,
    /// and which open pull requests close the issue, because GitHub
    /// reports those apart from the timeline. A verdict that became
    /// unknown is no change (the pull request behind it may only have left
    /// the window), while an unknown one that became "taken" is: something
    /// new takes the issue.
    ///
    /// A Drips application comment newer than any the earlier record saw
    /// is a change too. Only records that both read the comments compare
    /// them, and an older application leaving the window of read comments
    /// is none.
    pub fn differs_from(&self, other: &Self) -> bool {
        if self.state != other.state || self.assignees != other.assignees {
            return true;
        }
        if let (Some(before), Some(after)) = (&self.applications, &other.applications) {
            if after.latest_at > before.latest_at {
                return true;
            }
        }
        // What differs about one pull request that both records hold.
        let pr_differs = |left: &GhPr, right: &GhPr| {
            left.state != right.state
                || left.draft != right.draft
                // The REST fallback cannot tell whether a mention closes.
                || matches!((left.closes, right.closes), (Some(left), Some(right)) if left != right)
        };
        if self.truncated || other.truncated {
            let (Some(left), Some(right)) = (&self.prs, &other.prs) else {
                return false;
            };
            let known_to = |prs: &'_ [GhPr], pr: &GhPr| -> Option<GhPr> {
                prs.iter().find(|other| other.url == pr.url).cloned()
            };
            // A pull request both windows hold changed.
            let common_changed = left
                .iter()
                .any(|pr| known_to(right, pr).is_some_and(|other| pr_differs(pr, &other)));
            // An open pull request closes the issue on one side and is
            // missing on the other: GitHub lists those apart from the
            // timeline, so it is not the window that moved.
            let closes_only_in = |from: &[GhPr], to: &[GhPr]| {
                from.iter()
                    .filter(|pr| pr.claims && pr.closes == Some(true))
                    .any(|pr| known_to(to, pr).is_none())
            };
            // Known to known, or unknown to taken. Not the way back, nor an
            // unknown that a fuller read settled as available.
            let verdict_changed = match (self.available, other.available) {
                (Some(before), Some(after)) => before != after,
                (None, Some(taken)) => !taken,
                (_, None) => false,
            };
            return verdict_changed
                || common_changed
                || closes_only_in(left, right)
                || closes_only_in(right, left);
        }
        if self.linked_prs != other.linked_prs {
            return true;
        }
        // A record written before pull-request states were tracked has
        // nothing more to compare.
        let (Some(left), Some(right)) = (&self.prs, &other.prs) else {
            return false;
        };
        // Both lists are in URL order.
        left.len() != right.len()
            || left
                .iter()
                .zip(right)
                .any(|(left, right)| left.url != right.url || pr_differs(left, right))
    }
}

/// The pull requests of an issue, gathered from its link events in the
/// order they happened.
#[derive(Default)]
struct PrLinks {
    /// Pull requests that mention the issue. A mention stays when the pull
    /// request is linked by hand and unlinked again.
    mentions: BTreeMap<String, GhPr>,
    /// Pull requests that close the issue: linked by hand and not unlinked
    /// since, or listed by GitHub as closing it.
    closing: BTreeMap<String, GhPr>,
    /// [`GhIssueStatus::linked_prs`]: 0.3.1 added a pull request for a
    /// mention or a link and dropped it for an unlink, whatever came before.
    listed: BTreeSet<String>,
    /// Drips application comments among the REST timeline's events: when
    /// each was posted and by whom.
    applied: Evidence,
}

impl PrLinks {
    /// A cross-reference; `pr.closes` is what GitHub said of it, if anything.
    fn mention(&mut self, pr: GhPr) {
        self.listed.insert(pr.url.clone());
        let closes = self
            .mentions
            .get(&pr.url)
            .and_then(|known| known.closes)
            .max(pr.closes);
        self.mentions.insert(pr.url.clone(), GhPr { closes, ..pr });
    }

    fn link(&mut self, pr: GhPr) {
        self.listed.insert(pr.url.clone());
        self.closes(pr);
    }

    /// A pull request GitHub lists as closing the issue. That list is no
    /// link event, and 0.3.1 did not read it: it says what closes the
    /// issue and leaves [`GhIssueStatus::linked_prs`] alone.
    fn closes(&mut self, pr: GhPr) {
        self.closing.insert(
            pr.url.clone(),
            GhPr {
                closes: Some(true),
                ..pr
            },
        );
    }

    /// Removes the manual link, and only that.
    fn unlink(&mut self, url: &str) {
        self.listed.remove(url);
        self.closing.remove(url);
    }

    /// The pull requests and the 0.3.1 list.
    fn finish(self) -> (Vec<GhPr>, Vec<String>) {
        let mut prs = self.mentions;
        for (url, pr) in self.closing {
            match prs.get_mut(&url) {
                Some(known) => {
                    known.closes = Some(true);
                    if pr.state != "unknown" {
                        known.state = pr.state;
                        known.draft = pr.draft;
                    }
                }
                None => {
                    prs.insert(url, pr);
                }
            }
        }
        (
            prs.into_values().collect(),
            self.listed.into_iter().collect(),
        )
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct GitHubResult {
    pub status: Option<GhIssueStatus>,
    pub as_of: Option<DateTime<Utc>>,
    pub warnings: Vec<String>,
    pub partial: bool,
    /// The selected login's earliest visible comment in the requested wave.
    /// Only filled by a single-issue application read.
    #[serde(skip)]
    pub selected_application_at: Option<DateTime<Utc>>,
    /// A cached observation answered after the refresh stopped.
    #[serde(skip)]
    pub cached_fallback: bool,
    /// The check itself succeeded and what it read leaves the verdict
    /// open, which is the only reason the result is partial: the facts in
    /// `status` are GitHub's as of `as_of`.
    #[serde(skip)]
    pub unsettled: bool,
    /// A definitive answer that there is nothing to check: GitHub has no
    /// such issue (it was deleted, the number is a pull request, the
    /// repository is gone or out of reach), or the Wave record names none.
    /// Unlike a check that failed, asking again would say the same.
    #[serde(skip)]
    pub missing: bool,
}

impl GitHubResult {
    fn project_wave(&mut self, read: StatusRead<'_>, events: &applications::Events) {
        let (Some(wave), Some(status)) = (read.wave, self.status.as_mut()) else {
            return;
        };
        if let Some(all) = &status.applications {
            status.wave_applications =
                Some(Box::new(applications::in_wave(events, wave, all.truncated)));
            if let Some(login) = read.selected_login {
                self.selected_application_at = applications::wave_events(events, wave)
                    .filter(|(_, applicant)| applicant.eq_ignore_ascii_case(login))
                    .map(|(at, _)| at)
                    .min();
            }
        }
    }

    fn warn(&mut self, warning: String) {
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }

    fn failed(warning: String) -> Self {
        Self {
            partial: true,
            warnings: vec![warning],
            ..Self::default()
        }
    }

    /// There is no such issue to check, for the reason in `warning`.
    fn absent(warning: String) -> Self {
        Self {
            missing: true,
            ..Self::failed(warning)
        }
    }

    /// A result that is not verified keeps the facts it has, but no
    /// verdict: nobody may read "available" from an incomplete check.
    fn without_unverified_verdict(mut self) -> Self {
        if let Some(status) = self.status.as_mut().filter(|_| self.partial) {
            status.available = None;
            status.taken_by = None;
        }
        self
    }

    /// GitHub's answer is known: a status that is cached or was just fetched.
    pub fn verified(&self) -> bool {
        !self.partial && self.status.is_some()
    }

    /// What GitHub reported when the check read it in full: the status of
    /// a verified result, or the facts of one whose verdict they leave
    /// open. `None` when the check failed, whatever older facts it kept.
    pub fn observed(&self) -> Option<&GhIssueStatus> {
        self.status
            .as_ref()
            .filter(|_| !self.partial || self.unsettled)
    }
}

/// The statuses of several issues, in the order they were asked for.
#[derive(Debug, Default)]
pub struct StatusBatch {
    pub results: Vec<GitHubResult>,
    /// The request budget ran out before every issue was checked.
    pub budget_exhausted: bool,
}

enum PageMatch {
    Available,
    Applicants { max: u64, requires_available: bool },
}

impl PageMatch {
    fn decide(&self, result: &GitHubResult, wave: Option<ApplicantWave>) -> Option<bool> {
        if result.missing {
            return Some(false);
        }
        let status = result.observed()?;
        match self {
            Self::Available => result.verified().then_some(status.available == Some(true)),
            Self::Applicants {
                max,
                requires_available,
            } => {
                let availability = if *requires_available {
                    status.available
                } else {
                    Some(true)
                };
                let bound = status.applicant_history(wave).and_then(|a| a.at_most(*max));
                if availability == Some(false) || bound == Some(false) {
                    Some(false)
                } else {
                    Some(availability? && bound?)
                }
            }
        }
    }
}

/// What checking a set of issues would cost, from the cache alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pending {
    /// Issues whose status must be fetched.
    pub fetch: u64,
    /// Issues answered by a cached status.
    pub cached: u64,
    /// A token is available, so [`BATCH_SIZE`] issues share one request.
    pub authenticated: bool,
}

impl Pending {
    /// GraphQL batches with a token, or an estimate for REST. A resumed
    /// check can skip cached pages and a long timeline can take extra ones.
    pub fn requests(self) -> u64 {
        if self.authenticated {
            self.fetch.div_ceil(BATCH_SIZE as u64)
        } else {
            self.fetch * 2
        }
    }
}

pub trait GitHubSource {
    fn issue_status(
        &self,
        store: &Store,
        repo: &str,
        number: u64,
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<GitHubResult>;
}

pub struct GitHubClient {
    gateway: Arc<Gateway>,
    ttl: Duration,
    token: OnceLock<Option<String>>,
    /// Why no more requests are sent in this run: GitHub's rate limit is
    /// used up, it rejected the token, or it cannot be reached. Asking again
    /// for the next batch would fail the same way and spend the budget.
    halted: OnceLock<String>,
}

#[derive(Debug)]
struct CachedPage {
    body: Value,
    etag: Option<String>,
    fetched_at: DateTime<Utc>,
    next: Option<String>,
}

#[derive(Clone, Copy)]
struct RestRead {
    freshness: Freshness,
    now: DateTime<Utc>,
    /// Pages older than an interrupted refresh require revalidation.
    retry_since: Option<DateTime<Utc>>,
}

/// Coverage required of both cached and newly fetched GitHub observations.
#[derive(Clone, Copy)]
struct StatusRead<'a> {
    now: DateTime<Utc>,
    applicants: bool,
    wave: Option<ApplicantWave>,
    selected_login: Option<&'a str>,
}

impl StatusRead<'_> {
    fn ordinary(now: DateTime<Utc>) -> Self {
        Self {
            now,
            applicants: false,
            wave: None,
            selected_login: None,
        }
    }

    fn applicants(now: DateTime<Utc>, wave: Option<ApplicantWave>) -> Result<Self> {
        if let Some(wave) = wave {
            ensure!(
                wave.number > 0 && wave.since < wave.until,
                "invalid applicant wave"
            );
            ensure!(wave.since <= now, "applicant wave has not started");
        }
        Ok(Self {
            now,
            applicants: true,
            wave,
            selected_login: None,
        })
    }

    fn covers(self, at: DateTime<Utc>) -> bool {
        self.wave
            .is_none_or(|wave| at >= wave.earliest_sample(self.now) && at <= self.now)
    }
}

/// The `owner/repo` and issue number a Wave issue points at on GitHub.
pub fn issue_reference(issue: &Value) -> Option<(String, u64)> {
    Some((repo_name(issue)?.to_owned(), github_issue_number(issue)?))
}

impl GitHubClient {
    pub fn new(gateway: Arc<Gateway>, ttl: Duration) -> Self {
        Self {
            gateway,
            ttl,
            token: OnceLock::new(),
            halted: OnceLock::new(),
        }
    }

    /// A client with the token given by the caller instead of taken from the
    /// environment or `gh`; `None` checks over REST without one.
    pub fn with_token(gateway: Arc<Gateway>, ttl: Duration, token: Option<String>) -> Self {
        let client = Self::new(gateway, ttl);
        client
            .token
            .set(token)
            .expect("a new client has no token yet");
        client
    }

    pub fn enrich_issue(
        &self,
        store: &Store,
        issue: &Value,
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<GitHubResult> {
        let batch = self.statuses(store, &[issue_reference(issue)], freshness, now)?;
        Ok(batch.results.into_iter().next().unwrap_or_default())
    }

    pub fn enrich(
        &self,
        store: &Store,
        repo: &str,
        number: u64,
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<GitHubResult> {
        let reference = Some((repo.to_owned(), number));
        let batch = self.statuses(store, &[reference], freshness, now)?;
        Ok(batch.results.into_iter().next().unwrap_or_default())
    }

    /// The GitHub status of each issue, `None` being a Wave issue without a
    /// GitHub reference. A status cached within the TTL costs nothing; the
    /// rest are fetched [`BATCH_SIZE`] issues per GraphQL request. Without
    /// a token, REST typically takes two requests per issue.
    pub fn statuses(
        &self,
        store: &Store,
        issues: &[Option<(String, u64)>],
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<StatusBatch> {
        self.statuses_for_page(store, issues, freshness, now, None)
    }

    /// As [`Self::statuses`], but when `needed` available issues have been
    /// confirmed in order, a prefix of the results suffices. Keep any more
    /// cached answers up to the next gap, and finish a GraphQL batch that
    /// was already requested. Pass `None` to check the whole list.
    pub fn statuses_for_page(
        &self,
        store: &Store,
        issues: &[Option<(String, u64)>],
        freshness: Freshness,
        now: DateTime<Utc>,
        needed: Option<usize>,
    ) -> Result<StatusBatch> {
        let page = needed.map(|needed| (needed, PageMatch::Available));
        self.check_page(store, issues, freshness, StatusRead::ordinary(now), page)
    }

    /// Checks applicant evidence and refreshes statuses that predate it.
    /// Set `page` to the remaining match count, applicant limit and
    /// whether the issues must be available. With `None`, checks every
    /// supplied issue.
    pub fn statuses_for_applicants(
        &self,
        store: &Store,
        issues: &[Option<(String, u64)>],
        freshness: Freshness,
        now: DateTime<Utc>,
        page: Option<(usize, u64, bool)>,
    ) -> Result<StatusBatch> {
        let page = page.map(|(remaining, max, requires_available)| {
            (
                remaining,
                PageMatch::Applicants {
                    max,
                    requires_available,
                },
            )
        });
        self.check_page(
            store,
            issues,
            freshness,
            StatusRead::applicants(now, None)?,
            page,
        )
    }

    /// As [`Self::statuses_for_applicants`], with a separate projection
    /// for `wave`. An availability-only page can omit the applicant limit.
    pub fn statuses_for_wave(
        &self,
        store: &Store,
        issues: &[Option<(String, u64)>],
        freshness: Freshness,
        now: DateTime<Utc>,
        wave: ApplicantWave,
        page: Option<(usize, Option<u64>, bool)>,
    ) -> Result<StatusBatch> {
        let page = page.and_then(|(remaining, max, requires_available)| {
            let matcher = match max {
                Some(max) => PageMatch::Applicants {
                    max,
                    requires_available,
                },
                None if requires_available => PageMatch::Available,
                None => return None,
            };
            Some((remaining, matcher))
        });
        self.check_page(
            store,
            issues,
            freshness,
            StatusRead::applicants(now, Some(wave))?,
            page,
        )
    }

    /// Read one issue's pull requests and wave applications, including the
    /// first visible application timestamp for one login in that same read.
    pub fn issue_for_wave(
        &self,
        store: &Store,
        issue: Option<(String, u64)>,
        freshness: Freshness,
        now: DateTime<Utc>,
        wave: ApplicantWave,
        login: &str,
    ) -> Result<(GitHubResult, bool)> {
        let mut read = StatusRead::applicants(now, Some(wave))?;
        read.selected_login = Some(login);
        let batch = self.check_page(store, &[issue], freshness, read, None)?;
        Ok((
            batch.results.into_iter().next().unwrap_or_default(),
            batch.budget_exhausted,
        ))
    }

    fn check_page(
        &self,
        store: &Store,
        issues: &[Option<(String, u64)>],
        freshness: Freshness,
        read: StatusRead<'_>,
        mut page: Option<(usize, PageMatch)>,
    ) -> Result<StatusBatch> {
        let now = read.now;
        let mut results: Vec<Option<GitHubResult>> = Vec::new();
        results.resize_with(issues.len(), || None);
        // Issues to fetch, by cache key; one fetch answers every duplicate.
        let mut queue: Vec<(String, String, u64, Vec<usize>)> = Vec::new();
        let mut queued: BTreeMap<String, usize> = BTreeMap::new();
        for (index, issue) in issues.iter().enumerate() {
            // Without a usable reference there is nothing to ask GitHub.
            let Some((repo, number)) = issue else {
                results[index] = Some(GitHubResult::absent(
                    "Wave issue has no GitHub repository or issue number".into(),
                ));
                continue;
            };
            let key = match status_key(repo, *number) {
                Ok(key) => key,
                Err(error) => {
                    results[index] = Some(GitHubResult::absent(format!(
                        "GitHub enrichment failed: {error:#}"
                    )));
                    continue;
                }
            };
            if let Some(slot) = queued.get(&key) {
                queue[*slot].3.push(index);
                continue;
            }
            let cached = read_status(store, &key)?;
            let eligible = cached.as_ref().and_then(|cached| cached.fresh_at(read));
            if freshness.allows_fetch(eligible, self.ttl, now) {
                queued.insert(key.clone(), queue.len());
                queue.push((key, repo.clone(), *number, vec![index]));
                continue;
            }
            results[index] = Some(match cached {
                Some(cached) => {
                    let mut result = cached.result_for(repo, *number, read);
                    if Freshness::Default.allows_fetch(Some(cached.fetched_at), self.ttl, now) {
                        result.warn(format!(
                            "using stale GitHub cache from {}",
                            cached.fetched_at
                        ));
                    }
                    result
                }
                // Offline: responses cached by the REST path may still answer.
                None => self.rest_status(store, repo, *number, freshness, read)?.0,
            });
        }

        // A later cache hit cannot substitute for an earlier issue we
        // still have to ask about. Advance only over the resolved prefix.
        let mut checked = 0;
        let mut page_full = |results: &mut Vec<Option<GitHubResult>>| {
            let Some((remaining, matcher)) = page.as_mut() else {
                return false;
            };
            while let Some(Some(result)) = results.get(checked) {
                let matches = matcher.decide(result, read.wave);
                if *remaining == 0 && matches.is_none() {
                    break;
                }
                if matches == Some(true) {
                    *remaining = remaining.saturating_sub(1);
                }
                checked += 1;
            }
            if *remaining == 0 {
                results.truncate(checked);
                return true;
            }
            false
        };
        if page_full(&mut results) {
            queue.clear();
        }

        let mut batch = StatusBatch::default();
        let token = if queue.is_empty() {
            &None
        } else {
            self.token.get_or_init(github_token)
        };
        match token {
            Some(token) => {
                for chunk in queue.chunks(BATCH_SIZE) {
                    if batch.budget_exhausted || self.halted.get().is_some() {
                        break;
                    }
                    let mut slots = vec![None; chunk.len()];
                    self.fetch_batch(store, token, chunk, &mut slots, read, &mut batch)?;
                    for ((_, _, _, indexes), result) in chunk.iter().zip(slots) {
                        if let Some(result) = result {
                            for &index in indexes {
                                results[index] = Some(result.clone());
                            }
                        }
                    }
                    if read.applicants && page_full(&mut results) {
                        break;
                    }
                }
            }
            None => {
                for (key, repo, number, indexes) in &queue {
                    if batch.budget_exhausted || self.halted.get().is_some() {
                        break;
                    }
                    let (mut result, facts) =
                        self.rest_status(store, repo, *number, freshness, read)?;
                    // Nothing more can be asked once the budget is spent. A
                    // read that completed, and left the verdict open or
                    // found no such issue, did not fail for want of requests.
                    let failed = result.partial && !result.unsettled && !result.missing;
                    batch.budget_exhausted =
                        failed && self.gateway.remaining() == 0 && self.halted.get().is_none();
                    let as_of = result.as_of.unwrap_or(now);
                    if let (Some(status), false) = (&result.status, result.partial) {
                        let cached = CachedStatus {
                            application_events: facts.and_then(|facts| facts.application_events),
                            ..CachedStatus::found(status.clone(), as_of)
                        };
                        write_status(store, key, &cached)?;
                    } else if result.missing {
                        // No older status may outlive GitHub's answer that
                        // the issue is gone.
                        write_status(store, key, &CachedStatus::missing(as_of))?;
                    } else if result.unsettled {
                        // A token can settle what REST left unknown. Let
                        // the next run retry, but keep the observation time.
                        invalidate_status(store, key, as_of)?;
                    } else {
                        let cached = read_status(store, key)?;
                        let stopped = batch.budget_exhausted || self.halted.get().is_some();
                        if let Some(facts) = facts
                            .filter(|facts| cached.as_ref().is_none_or(|cached| !facts.fit(cached)))
                        {
                            // The fresh issue or a timeline prefix superseded
                            // the old answer, including one still in flight.
                            // A failed retry must not invalidate its own
                            // already refreshed issue and timeline prefix.
                            invalidate_status(store, key, facts.fetched_at)?;
                        } else if let Some(cached) = cached.filter(|cached| {
                            stopped
                                && !Freshness::Default.allows_fetch(
                                    Some(cached.fetched_at),
                                    self.ttl,
                                    now,
                                )
                        }) {
                            // The check stopped at this issue: a status
                            // cached within the TTL stands in for the read
                            // that failed, never for one that succeeded.
                            result = cached.stand_in(repo, *number, result.warnings, read);
                        }
                    }
                    // REST requests are per issue. Its answer, together
                    // with cached answers that follow, can fill the page.
                    for &index in indexes {
                        results[index] = Some(result.clone());
                    }
                    if page_full(&mut results) {
                        break;
                    }
                }
            }
        }
        for (key, repo, number, indexes) in queue {
            match results.get(indexes[0]) {
                None => break,             // past the requested page
                Some(Some(_)) => continue, // already answered
                Some(None) => {}
            }
            // The check stopped before it had an answer for this issue.
            // A status cached within the TTL still is one, even when a
            // fresh one was asked for; otherwise the issue shares the
            // reason the check stopped.
            let reason = match self.halted.get() {
                Some(reason) if !batch.budget_exhausted => reason.clone(),
                _ => BUDGET_WARNING.into(),
            };
            let result = match self.cached_within_ttl(store, &key, now)? {
                Some(cached) => cached.stand_in(&repo, number, vec![reason], read),
                None => GitHubResult::failed(reason),
            };
            for index in indexes {
                if let Some(slot) = results.get_mut(index) {
                    *slot = Some(result.clone());
                }
            }
        }
        if read.applicants {
            page_full(&mut results);
        }
        batch.results = results
            .into_iter()
            .map(|result| result.unwrap_or_default().without_unverified_verdict())
            .collect();
        Ok(batch)
    }

    /// The cached status under `key`, while the TTL still vouches for it.
    fn cached_within_ttl(
        &self,
        store: &Store,
        key: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<CachedStatus>> {
        Ok(read_status(store, key)?.filter(|cached| {
            !Freshness::Default.allows_fetch(Some(cached.fetched_at), self.ttl, now)
        }))
    }

    /// Current issue facts at least as recent as a search observation.
    /// No timeline lookup, token discovery or network request.
    pub(crate) fn cached_status_since(
        &self,
        store: &Store,
        repo: &str,
        number: u64,
        since: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Option<GhIssueStatus>> {
        let key = status_key(repo, number)?;
        Ok(self
            .cached_within_ttl(store, &key, now)?
            .filter(|cached| cached.fetched_at >= since)
            .and_then(|cached| cached.status))
    }

    /// What [`Self::statuses`] would have to fetch. Makes no request.
    pub fn pending(
        &self,
        store: &Store,
        issues: &[Option<(String, u64)>],
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<Pending> {
        self.pending_for(store, issues, freshness, StatusRead::ordinary(now))
    }

    /// The cache-only forecast for an applicant check.
    pub fn pending_applicants(
        &self,
        store: &Store,
        issues: &[Option<(String, u64)>],
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<Pending> {
        self.pending_for(store, issues, freshness, StatusRead::applicants(now, None)?)
    }

    /// Cache-only forecast including any refresh needed for a wave projection.
    pub fn pending_for_wave(
        &self,
        store: &Store,
        issues: &[Option<(String, u64)>],
        freshness: Freshness,
        now: DateTime<Utc>,
        wave: ApplicantWave,
    ) -> Result<Pending> {
        self.pending_for(
            store,
            issues,
            freshness,
            StatusRead::applicants(now, Some(wave))?,
        )
    }

    fn pending_for(
        &self,
        store: &Store,
        issues: &[Option<(String, u64)>],
        freshness: Freshness,
        read: StatusRead<'_>,
    ) -> Result<Pending> {
        let mut keys = BTreeSet::new();
        let mut pending = Pending {
            fetch: 0,
            cached: 0,
            authenticated: self.token.get_or_init(github_token).is_some(),
        };
        for (repo, number) in issues.iter().flatten() {
            let Ok(key) = status_key(repo, *number) else {
                continue;
            };
            if !keys.insert(key.clone()) {
                continue;
            }
            let cached = read_status(store, &key)?;
            let as_of = cached.as_ref().and_then(|cached| cached.fresh_at(read));
            if freshness.allows_fetch(as_of, self.ttl, read.now) {
                pending.fetch += 1;
            } else if cached.is_some() {
                pending.cached += 1;
            }
        }
        Ok(pending)
    }

    /// One GraphQL request for `chunk`, filling `slots` in the same order.
    fn fetch_batch(
        &self,
        store: &Store,
        token: &str,
        chunk: &[(String, String, u64, Vec<usize>)],
        slots: &mut [Option<GitHubResult>],
        read: StatusRead<'_>,
        batch: &mut StatusBatch,
    ) -> Result<()> {
        let now = read.now;
        let issues: Vec<_> = chunk
            .iter()
            .map(|(_, repo, number, _)| (repo.as_str(), *number))
            .collect();
        let (body, aliases) = batch_query(&issues);
        let fail_all = |slots: &mut [Option<GitHubResult>], warning: String| {
            for slot in slots {
                *slot = Some(GitHubResult::failed(warning.clone()));
            }
        };
        let request = GraphQlRequest {
            bearer_token: token.to_owned(),
            body: serde_json::to_vec(&body)?,
        };
        let response = match self.gateway.github_graphql::<Value>(&request) {
            Ok(response) => response,
            // When the check stops, the caller answers for the issues
            // that are left, this batch included.
            Err(error) if error.downcast_ref::<BudgetExhausted>().is_some() => {
                batch.budget_exhausted = true;
                return Ok(());
            }
            // The next batch would fail the same way.
            Err(error) => {
                self.halted.get_or_init(|| halt_reason(&error));
                return Ok(());
            }
        };
        let body = response.body.unwrap_or(Value::Null);
        let errors = body["errors"].as_array().map_or(&[][..], Vec::as_slice);
        let rate_limited = errors.iter().any(|error| {
            error["type"] == "RATE_LIMITED"
                || error["message"]
                    .as_str()
                    .is_some_and(|message| message.to_ascii_lowercase().contains("rate limit"))
        });
        if rate_limited {
            let reset = response
                .headers
                .get("x-ratelimit-reset")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse().ok())
                .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
                .map_or_else(String::new, |time| {
                    format!(" until {}", time.to_rfc3339_opts(SecondsFormat::Secs, true))
                });
            self.halted.get_or_init(|| {
                format!("GitHub's rate limit is used up{reset}; the check stopped")
            });
            return Ok(());
        }
        // An error names what it broke by its path of aliases. One without
        // a path may have broken anything, so no part of the answer counts.
        let pathless = errors
            .iter()
            .find(|error| error["path"].as_array().is_none_or(|path| path.is_empty()));
        let Some(data) = body["data"].as_object().filter(|_| pathless.is_none()) else {
            let reason = pathless
                .or(errors.first())
                .map_or_else(|| "no data".to_owned(), error_message);
            fail_all(slots, format!("GitHub query failed: {reason}"));
            return Ok(());
        };
        // An error at a repository covers its issues, and one below an
        // issue (in its timeline, say) covers that issue.
        for (((key, repo, number, _), slot), (repo_alias, issue_alias)) in
            chunk.iter().zip(slots).zip(&aliases)
        {
            let repository = data.get(repo_alias).unwrap_or(&Value::Null);
            let node = &repository[issue_alias.as_str()];
            let relevant = errors.iter().filter(|error| {
                error["path"].as_array().is_some_and(|path| {
                    path.iter()
                        .zip([repo_alias, issue_alias])
                        .all(|(field, alias)| field == alias)
                })
            });
            let error = relevant.clone().next();
            let missing = || format!("GitHub issue {repo}#{number} is unavailable");
            // GitHub names the repository or the issue itself as not found.
            // Deeper down, the same error is about a part of the answer.
            let not_found = |error: &Value| {
                error["type"] == "NOT_FOUND"
                    && error["path"].as_array().is_some_and(|at| at.len() <= 2)
            };
            if node.is_null() && error.is_some_and(not_found) {
                let cached = CachedStatus::missing(now);
                write_status(store, key, &cached)?;
                *slot = Some(cached.result(repo, *number));
                continue;
            }

            // A renamed repository answers under its new name, and so do its PR URLs.
            let renamed = repository["nameWithOwner"]
                .as_str()
                .filter(|name| !name.eq_ignore_ascii_case(repo) && valid_repo(name).is_ok());
            let own = renamed.unwrap_or(repo);
            let status = if error.is_none() {
                parse_issue(own, node)
            } else if relevant.clone().all(|e| {
                matches!(
                    e["path"][2].as_str(),
                    Some("timelineItems" | "closedByPullRequestsReferences")
                )
            }) {
                // Only PR fields failed. A confirmed closure or assignment already
                // settles availability and supersedes an older available verdict.
                node["state"]
                    .as_str()
                    .filter(|state| matches!(*state, "OPEN" | "CLOSED"))
                    .and_then(|state| taken_without_prs(own, state, graphql_assignees(node)?))
            } else {
                None
            };
            let Some(mut status) = status else {
                let message = match error {
                    Some(error) => format!(
                        "GitHub could not check {repo}#{number}: {}",
                        error_message(error)
                    ),
                    None if node.is_null() => missing(),
                    None => format!("GitHub returned unexpected content for {repo}#{number}"),
                };
                *slot = Some(GitHubResult::failed(message));
                continue;
            };
            let evidence = parse_applications(&node["comments"]);
            status.applications = evidence.as_ref().map(|e| Box::new(e.summary()));
            let cached = CachedStatus {
                application_events: evidence.map(|e| e.events),
                renamed: renamed.map(str::to_owned),
                ..CachedStatus::found(status, now)
            };
            write_status(store, key, &cached)?;
            let mut result = cached.result_for(repo, *number, read);
            if let Some(error) = error {
                result.warn(format!(
                    "GitHub could not read PR links for {repo}#{number}: {}",
                    error_message(error)
                ));
            }
            *slot = Some(result);
        }
        Ok(())
    }

    fn page(
        &self,
        store: &Store,
        url: &str,
        read: RestRead,
        result: &mut GitHubResult,
    ) -> Result<Option<CachedPage>> {
        let RestRead {
            freshness,
            now,
            retry_since,
        } = read;
        let cached = read_cache(store, url)?;
        // Keep the original ETag for conditional requests, but never
        // combine a pre-refresh page with newly observed facts offline.
        let as_of = cached
            .as_ref()
            .map(|page| page.fetched_at)
            .filter(|at| retry_since.is_none_or(|since| *at >= since));
        if !freshness.allows_fetch(as_of, self.ttl, now) {
            if as_of.is_none() && cached.is_some() {
                result.partial = true;
                result.warn("cached GitHub response predates an incomplete refresh; rerun online to finish the check".into());
                return Ok(None);
            }
            match &cached {
                Some(page) if Freshness::Default.allows_fetch(as_of, self.ttl, now) => {
                    result.warn(format!("using stale GitHub cache from {}", page.fetched_at));
                }
                None => {
                    result.partial = true;
                    result.warn("no cached GitHub response in offline mode".to_string());
                }
                _ => {}
            }
            return Ok(cached);
        }

        let token = self.token.get_or_init(github_token);
        if token.is_none() {
            result.warn(UNAUTHENTICATED.to_string());
            result.warn(TOKEN_HINT.to_string());
        }
        if let Some(reason) = self.halted.get() {
            result.partial = true;
            result.warn(reason.clone());
            return Ok(cached);
        }
        let mut request = GetRequest::new(url);
        request.bearer_token.clone_from(token);
        request.accept = Some("application/vnd.github+json".into());
        request.etag = cached.as_ref().and_then(|page| page.etag.clone());
        let response = match self.gateway.get_json::<Value>(request) {
            Ok(response) => response,
            // GitHub answers 410 for an issue that was deleted: as final an
            // answer as a 404, and kept like one.
            Err(error)
                if error
                    .downcast_ref::<HttpStatus>()
                    .is_some_and(|error| error.status == 410) =>
            {
                let page = CachedPage {
                    body: Value::Null,
                    etag: None,
                    fetched_at: now,
                    next: None,
                };
                write_cache(store, url, &page)?;
                return Ok(Some(page));
            }
            Err(error) => {
                result.partial = true;
                result.warn(if error.downcast_ref::<BudgetExhausted>().is_some() {
                    BUDGET_WARNING.into()
                } else if halts_every_issue(&error) {
                    self.halted.get_or_init(|| halt_reason(&error)).clone()
                } else {
                    format!("GitHub request failed for {url}: {error}")
                });
                return Ok(cached);
            }
        };
        let page = match response.status {
            304 => {
                let Some(mut page) = cached else {
                    result.partial = true;
                    result.warn(format!(
                        "GitHub returned 304 without cached content for {url}"
                    ));
                    return Ok(None);
                };
                page.fetched_at = now;
                if response.etag.is_some() {
                    page.etag = response.etag;
                }
                if response.headers.contains_key(header::LINK) {
                    page.next = next_url(&response.headers);
                }
                page
            }
            404 => CachedPage {
                body: Value::Null,
                etag: None,
                fetched_at: now,
                next: None,
            },
            _ => {
                let Some(body) = response.body else {
                    result.partial = true;
                    result.warn(format!("GitHub returned no content for {url}"));
                    return Ok(cached);
                };
                let timeline = Url::parse(url)?.path().ends_with("/timeline");
                if !valid_page(&body, timeline) {
                    result.partial = true;
                    result.warn(format!("GitHub returned unexpected content for {url}"));
                    return Ok(cached);
                }
                let next = next_url(&response.headers);
                CachedPage {
                    body,
                    etag: response.etag,
                    fetched_at: now,
                    next,
                }
            }
        };
        write_cache(store, url, &page)?;
        Ok(Some(page))
    }
}

impl GitHubSource for GitHubClient {
    /// The REST path: the issue, then every page of its timeline. It is the
    /// fallback of [`GitHubClient::statuses`] when no token is available.
    fn issue_status(
        &self,
        store: &Store,
        repo: &str,
        number: u64,
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<GitHubResult> {
        let (result, _) =
            self.rest_status(store, repo, number, freshness, StatusRead::ordinary(now))?;
        Ok(result)
    }
}

/// What the REST path read of an issue itself, as GitHub shows it now.
struct IssueFacts {
    state: String,
    assignees: BTreeSet<String>,
    fetched_at: DateTime<Utc>,
    timeline_read: bool,
    application_events: Option<applications::Events>,
}

impl IssueFacts {
    /// Whether a cached status can still be true of the issue: it exists,
    /// in this state, with these assignees. Once a timeline page was read,
    /// its links may also supersede the cache, even if later pages failed.
    fn fit(&self, cached: &CachedStatus) -> bool {
        !self.timeline_read
            && cached.status.as_ref().is_some_and(|status| {
                status.state == self.state && status.assignees.iter().eq(&self.assignees)
            })
    }

    /// The status of an issue that is taken whatever its pull requests
    /// are, because it is closed or assigned. They were not read in full,
    /// so the status holds none ([`GhIssueStatus::prs`] is `None`) and is
    /// [`GhIssueStatus::truncated`]: its lists are not compared.
    fn taken(&self, repo: &str) -> Option<GhIssueStatus> {
        taken_without_prs(repo, &self.state, self.assignees.iter().cloned())
    }
}

fn taken_without_prs(
    repo: &str,
    state: &str,
    assignees: impl IntoIterator<Item = String>,
) -> Option<GhIssueStatus> {
    let status = GhIssueStatus::derive(repo, state, assignees, [], None, true);
    status.taken_by?;
    Some(GhIssueStatus {
        prs: None,
        ..status
    })
}

impl GitHubClient {
    /// [`GitHubSource::issue_status`], with what was read of the issue
    /// itself when that is current: not an older copy kept because its
    /// refresh failed.
    fn rest_status(
        &self,
        store: &Store,
        repo: &str,
        number: u64,
        freshness: Freshness,
        check: StatusRead<'_>,
    ) -> Result<(GitHubResult, Option<IssueFacts>)> {
        let now = check.now;
        let mut result = GitHubResult::default();
        let issue_url = issue_url(repo, number)?;
        // A direct REST read can also name numbers outside GraphQL's range,
        // for which there is no derived status key.
        let retry_since = match status_key(repo, number) {
            Ok(key) => read_cache(store, &key)?
                .filter(|page| page.body["retry"] == true)
                .map(|page| page.fetched_at),
            Err(_) => None,
        };
        // A still-fresh REST page may predate the requested wave. Reuse
        // its ETag but revalidate it before counting applications.
        let retry_since = if freshness == Freshness::Offline {
            retry_since
        } else {
            retry_since.max(check.wave.map(|wave| wave.earliest_sample(now)))
        };
        let read = RestRead {
            freshness,
            now,
            retry_since,
        };
        let Some(issue) = self.page(store, &issue_url, read, &mut result)? else {
            return Ok((result, None));
        };
        result.as_of = Some(issue.fetched_at);
        let current = !result.partial;
        // The endpoint answers for a pull request too, which is no issue:
        // the number then names nothing anybody could pick up.
        let is_issue = issue.body.get("pull_request").is_none_or(Value::is_null);
        let state = issue.body.get("state").and_then(Value::as_str);
        let Some(state) = state.filter(|_| is_issue) else {
            // GitHub's own answer, unless this is an old copy of it that
            // could not be refreshed.
            result.missing = !result.partial;
            result.partial = true;
            result.warn(format!("GitHub issue {repo}#{number} is unavailable"));
            return Ok((result, None));
        };
        let mut assignees = issue.body["assignees"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|user| user["login"].as_str().map(str::to_owned))
            .collect::<BTreeSet<_>>();
        if let Some(assignee) = issue.body["assignee"]["login"].as_str() {
            assignees.insert(assignee.to_owned());
        }
        let read_at = result.as_of;
        let (links, timeline_read) =
            self.timeline(store, &issue_url, (repo, number), read, &mut result)?;
        let mut facts = current.then(|| IssueFacts {
            state: state.to_ascii_lowercase(),
            assignees: assignees.clone(),
            fetched_at: issue.fetched_at,
            timeline_read,
            application_events: None,
        });
        // The pull requests were not all read as they are now. A closed or
        // assigned issue is taken all the same, and that much is an answer.
        if let Some(status) = facts
            .as_ref()
            .filter(|_| result.partial)
            .and_then(|facts| facts.taken(repo))
        {
            result.partial = false;
            result.as_of = read_at;
            result.status = Some(status);
            return Ok((result, facts));
        }
        let Some(mut links) = links else {
            return Ok((result, facts));
        };
        let evidence = std::mem::take(&mut links.applied);
        let (prs, listed) = links.finish();
        let status = GhIssueStatus {
            applications: Some(Box::new(evidence.summary())),
            ..GhIssueStatus::derive(repo, state, assignees, prs, Some(listed), false)
        };
        let can_project = !result.partial && result.as_of.is_some_and(|at| check.covers(at));
        // REST does not say whether a cross-reference closes the issue, so
        // an open pull request elsewhere leaves the answer open.
        if let Some(doubt) = status.doubt(repo, number) {
            result.unsettled = !result.partial;
            result.partial = true;
            result.warn(doubt);
        }
        result.status = Some(status);
        if can_project {
            result.project_wave(check, &evidence.events);
        }
        if let Some(facts) = &mut facts {
            facts.application_events = Some(evidence.events);
        }
        Ok((result.without_unverified_verdict(), facts))
    }

    /// The links if every page was read, and whether any page was read
    /// successfully before a failure forced a fallback to cached data.
    fn timeline(
        &self,
        store: &Store,
        issue_url: &str,
        (repo, number): (&str, u64),
        policy: RestRead,
        result: &mut GitHubResult,
    ) -> Result<(Option<PrLinks>, bool)> {
        let mut next = Some(format!("{issue_url}/timeline?per_page=100"));
        let mut visited = BTreeSet::new();
        let mut links = PrLinks::default();
        let mut read = false;
        while let Some(url) = next.take() {
            if !safe_api_url(&url) || !visited.insert(url.clone()) {
                result.partial = true;
                result.warn("GitHub supplied an invalid timeline pagination link".to_string());
                return Ok((None, read));
            }
            let Some(page) = self.page(store, &url, policy, result)? else {
                return Ok((None, read));
            };
            result.as_of = result.as_of.map(|time| time.min(page.fetched_at));
            let Some(events) = page.body.as_array() else {
                result.partial = true;
                result.warn(format!(
                    "GitHub timeline for {repo}#{number} is unavailable"
                ));
                return Ok((None, read));
            };
            read |= !result.partial;
            for event in events {
                apply_pr_event(event, &mut links);
                if !event["event"].is_string() {
                    links.applied.truncated = true;
                } else if event["event"] == "commented" {
                    links.applied.record(rest_comment(event));
                }
            }
            next = page.next;
        }
        Ok((Some(links), read))
    }
}

/// Why a failed request stops the whole check, as a warning. The token is
/// never part of it.
pub(crate) fn halt_reason(error: &anyhow::Error) -> String {
    match error.downcast_ref::<HttpStatus>() {
        Some(HttpStatus { status: 401, .. }) => {
            "GitHub rejected the token (HTTP 401); check GITHUB_TOKEN/GH_TOKEN or run `gh auth login`. The check stopped: it does not fall back to requests without a token".into()
        }
        Some(HttpStatus {
            status: status @ (403 | 429),
            retry_after: Some(delay),
            ..
        }) => format!(
            "GitHub's rate limit is used up (HTTP {status}, retry in {}s); the check stopped",
            delay.as_secs_f64().ceil()
        ),
        Some(HttpStatus { status: 403, .. }) => {
            "GitHub refused the request (HTTP 403): the token may lack access, or a rate limit applies; the check stopped".into()
        }
        Some(HttpStatus { status, .. }) => {
            format!("GitHub answered HTTP {status}; the check stopped")
        }
        None => format!("GitHub request failed ({error:#}); the check stopped"),
    }
}

/// Whether a failed REST request says the next issue would fail too: an
/// authentication or rate-limit refusal, a server error, or no connection.
/// Other statuses, such as a moved repository, concern one issue.
fn halts_every_issue(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<HttpStatus>()
        .is_none_or(|error| matches!(error.status, 401 | 403 | 429 | 500..=599))
}

/// The fields of one issue in a batch query.
fn issue_fields() -> String {
    issue_fragment("url state isDraft", "", "", false)
}

fn issue_fragment(pr: &str, timeline_alias: &str, extra: &str, history: bool) -> String {
    let assignees = assignees_fragment(history);
    let comments = comments_fragment(history);
    format!(
        "fragment S on Issue{{state {assignees} \
         closedByPullRequestsReferences(first:{CLOSING_PRS},includeClosedPrs:true,orderByState:true){{pageInfo{{hasNextPage}} nodes{{{pr}}}}} \
         {timeline_alias}timelineItems(last:{TIMELINE_EVENTS},itemTypes:[CROSS_REFERENCED_EVENT,CONNECTED_EVENT,DISCONNECTED_EVENT]){{pageInfo{{hasPreviousPage}} nodes{{__typename \
         ...on CrossReferencedEvent{{willCloseTarget source{{__typename ...on PullRequest{{{pr}}}}}}} \
         ...on ConnectedEvent{{subject{{__typename ...on PullRequest{{{pr}}}}}}} \
         ...on DisconnectedEvent{{subject{{__typename ...on PullRequest{{url}}}}}}}}}} \
         {extra} {comments}}}"
    )
}

fn assignees_fragment(history: bool) -> String {
    let pagination = if history {
        "pageInfo{hasNextPage} "
    } else {
        ""
    };
    format!("assignees(first:{ASSIGNEES}){{{pagination}nodes{{login}}}}")
}

fn comments_fragment(history: bool) -> String {
    let url = if history { "url " } else { "" };
    format!(
        "comments(last:{COMMENTS}){{pageInfo{{hasPreviousPage}} nodes{{createdAt {url}body author{{__typename login}}}}}}"
    )
}

/// One query for every issue: a `repository` alias per repository with an
/// `issue` alias per number inside it. Repository names travel as GraphQL
/// variables, never inside the query text; the aliases and issue numbers in
/// it are generated here. Returns the request body and each issue's
/// `(repository alias, issue alias)`.
fn batch_query(issues: &[(&str, u64)]) -> (Value, Vec<(String, String)>) {
    query_with_fields(issues, &issue_fields())
}

fn query_with_fields(issues: &[(&str, u64)], fields: &str) -> (Value, Vec<(String, String)>) {
    let mut repos: Vec<(String, BTreeSet<u64>)> = Vec::new();
    let mut aliases = Vec::with_capacity(issues.len());
    for (repo, number) in issues {
        let repo = repo.to_ascii_lowercase();
        let slot = repos
            .iter()
            .position(|(known, _)| *known == repo)
            .unwrap_or_else(|| {
                repos.push((repo, BTreeSet::new()));
                repos.len() - 1
            });
        repos[slot].1.insert(*number);
        aliases.push((format!("r{slot}"), format!("i{number}")));
    }
    let mut declared = Vec::new();
    let mut selections = String::new();
    let mut variables = Map::new();
    for (slot, (repo, numbers)) in repos.iter().enumerate() {
        let (owner, name) = repo.split_once('/').unwrap_or((repo, ""));
        declared.push(format!("$o{slot}:String!,$n{slot}:String!"));
        variables.insert(format!("o{slot}"), owner.into());
        variables.insert(format!("n{slot}"), name.into());
        selections.push_str(&format!(
            "r{slot}:repository(owner:$o{slot},name:$n{slot}){{nameWithOwner "
        ));
        for number in numbers {
            selections.push_str(&format!("i{number}:issue(number:{number}){{...S}} "));
        }
        selections.push('}');
    }
    let query = format!("query({}){{{selections}}} {fields}", declared.join(","));
    (json!({ "query": query, "variables": variables }), aliases)
}

/// GitHub's message for one GraphQL error, shortened.
pub(crate) fn error_message(error: &Value) -> String {
    let message = error["message"].as_str().unwrap_or("unknown error");
    let kind = error["type"].as_str().unwrap_or_default();
    let message: String = message
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(200)
        .collect();
    if kind.is_empty() {
        message
    } else {
        format!("{message} ({kind})")
    }
}

fn graphql_assignees(node: &Value) -> Option<Vec<String>> {
    node["assignees"]["nodes"]
        .as_array()?
        .iter()
        .map(|user| user["login"].as_str().map(str::to_owned))
        .collect()
}

/// The status in one `issue` node of a batch response. `None` when the
/// node is not a complete answer: a part GitHub left out or nulled (as it
/// does when resolving it fails) could be the pull request that takes the
/// issue.
fn parse_issue(repo: &str, node: &Value) -> Option<GhIssueStatus> {
    let state = node["state"].as_str()?;
    let assignees = graphql_assignees(node)?;
    let pull_request = |node: &Value, closes: bool| -> Option<GhPr> {
        Some(GhPr::new(
            node["url"].as_str()?,
            node["state"].as_str().unwrap_or("unknown"),
            node["isDraft"].as_bool().unwrap_or(false),
            Some(closes),
        ))
    };
    // What an event refers to: `Some(None)` is something other than a pull
    // request, such as an issue.
    let referenced = |node: &Value, closes: bool| -> Option<Option<GhPr>> {
        match node.as_object()?.get("__typename")?.as_str()? {
            "PullRequest" => pull_request(node, closes).map(Some),
            _ => Some(None),
        }
    };
    // In timeline order, so a later unlink undoes an earlier link, as it
    // does on the REST path.
    let mut links = PrLinks::default();
    let timeline = &node["timelineItems"];
    // Without it nothing says that these are all the events.
    let truncated = timeline["pageInfo"]["hasPreviousPage"].as_bool()?;
    for event in timeline["nodes"].as_array()? {
        match event.as_object()?.get("__typename")?.as_str()? {
            "CrossReferencedEvent" => {
                // Without it nothing says that the mention does not close.
                let closes = event["willCloseTarget"].as_bool()?;
                if let Some(pr) = referenced(&event["source"], closes)? {
                    links.mention(pr);
                }
            }
            "ConnectedEvent" => {
                if let Some(pr) = referenced(&event["subject"], true)? {
                    links.link(pr);
                }
            }
            "DisconnectedEvent" => {
                if let Some(pr) = referenced(&event["subject"], false)? {
                    links.unlink(&pr.url);
                }
            }
            _ => {}
        }
    }
    // The pull requests that close the issue as of now.
    let closing = &node["closedByPullRequestsReferences"];
    let nodes = closing["nodes"].as_array()?;
    let truncated = truncated
        || closing["pageInfo"]["hasNextPage"]
            .as_bool()
            .unwrap_or(nodes.len() >= CLOSING_PRS as usize);
    for node in nodes {
        links.closes(pull_request(node, true)?);
    }
    let (prs, listed) = links.finish();
    Some(GhIssueStatus::derive(
        repo,
        state,
        assignees,
        prs,
        Some(listed),
        truncated,
    ))
}

/// The Drips applications among the last [`COMMENTS`] comments of a batch
/// response's `issue` node. `None` when GitHub left them out: they never
/// decide availability, so the rest of the status still stands.
fn graphql_comment(comment: &Value) -> Option<Comment<'_>> {
    Some(Comment {
        author: comment["author"]["login"].as_str(),
        bot: comment["author"]["__typename"] == "Bot",
        created_at: comment["createdAt"]
            .as_str()
            .and_then(|time| time.parse().ok()),
        body: comment["body"].as_str()?,
    })
}

fn parse_applications(comments: &Value) -> Option<Evidence> {
    let truncated = comments["pageInfo"]["hasPreviousPage"].as_bool()?;
    let nodes = comments["nodes"].as_array()?;
    let mut evidence = Evidence {
        truncated,
        ..Evidence::default()
    };
    for node in nodes {
        evidence.record(graphql_comment(node));
    }
    Some(evidence)
}

/// The readable text and author of a REST timeline comment event.
fn rest_comment(event: &Value) -> Option<Comment<'_>> {
    let user = if event["user"].is_object() {
        &event["user"]
    } else {
        &event["actor"]
    };
    Some(Comment {
        author: user["login"].as_str(),
        bot: user["type"] == "Bot",
        created_at: event["created_at"]
            .as_str()
            .and_then(|time| time.parse().ok()),
        body: event["body"].as_str()?,
    })
}

// Match the REST projections we cache, leaving other URL namespaces alone.
pub(crate) fn valid_cached_page(key: &str, body: &Value) -> bool {
    if body.is_null() {
        return true; // cached 404
    }
    let Ok(url) = Url::parse(key) else {
        return true;
    };
    if url.host_str() != Some(HOST) {
        return true;
    }
    let parts: Vec<_> = url.path().split('/').collect();
    match parts.as_slice() {
        ["", "repos", _, _, "issues", _] => valid_page(body, false),
        ["", "repos", _, _, "issues", _, "timeline"]
        | ["", "repositories", _, "issues", _, "timeline"] => valid_page(body, true),
        _ => true,
    }
}

fn valid_page(body: &Value, timeline: bool) -> bool {
    if timeline {
        body.is_array()
    } else {
        body.get("state").is_some_and(Value::is_string)
    }
}

/// `owner/name` in lower case, when both parts are plain GitHub names.
fn valid_repo(repo: &str) -> Result<String> {
    let Some((owner, name)) = repo.split_once('/') else {
        bail!("GitHub repository must be owner/name");
    };
    let valid_segment = |segment: &str| {
        !segment.is_empty()
            && !matches!(segment, "." | "..")
            && segment
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    };
    ensure!(
        valid_segment(owner) && valid_segment(name),
        "invalid GitHub repository name"
    );
    Ok(repo.to_ascii_lowercase())
}

fn issue_url(repo: &str, number: u64) -> Result<String> {
    let repo = valid_repo(repo)?;
    ensure!(number > 0, "GitHub issue number must be positive");
    Ok(format!("https://{HOST}/repos/{repo}/issues/{number}"))
}

/// The cache key of an issue's status. It shares the table of cached REST
/// responses, whose keys are URLs.
fn status_key(repo: &str, number: u64) -> Result<String> {
    let repo = valid_repo(repo)?;
    ensure!(number > 0, "GitHub issue number must be positive");
    // GraphQL integers are 32-bit: a larger one would fail its whole batch.
    ensure!(
        number <= i32::MAX as u64,
        "GitHub issue number is out of range"
    );
    Ok(format!("status:{repo}#{number}"))
}

fn safe_api_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some(HOST)
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.path().ends_with("/timeline")
    })
}

fn next_url(headers: &header::HeaderMap) -> Option<String> {
    headers
        .get_all(header::LINK)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .find_map(next_link)
        .map(str::to_owned)
}

fn next_link(header: &str) -> Option<&str> {
    header.split(',').find_map(|part| {
        let (url, parameters) = part.trim().strip_prefix('<')?.split_once('>')?;
        parameters
            .split(';')
            .any(|parameter| {
                parameter
                    .trim()
                    .split_once('=')
                    .is_some_and(|(key, value)| {
                        key.trim() == "rel"
                            && value
                                .trim()
                                .trim_matches('"')
                                .split_whitespace()
                                .any(|rel| rel == "next")
                    })
            })
            .then_some(url)
    })
}

fn apply_pr_event(event: &Value, links: &mut PrLinks) {
    let source = &event["source"]["issue"];
    let target = &event["subject"];
    let pull_request = [source, target].into_iter().find_map(|issue| {
        let pr = issue.get("pull_request")?.as_object()?;
        let url = pr
            .get("html_url")
            .and_then(Value::as_str)
            .or_else(|| issue["html_url"].as_str())?;
        let merged = pr.get("merged_at").is_some_and(|at| !at.is_null());
        let state = if merged {
            "merged"
        } else {
            issue["state"].as_str().unwrap_or("unknown")
        };
        Some((url, state, issue["draft"].as_bool().unwrap_or(false)))
    });
    let Some((url, state, draft)) = pull_request else {
        return;
    };
    match event["event"].as_str() {
        // REST does not say whether a cross-reference closes the issue.
        Some("cross-referenced") => links.mention(GhPr::new(url, state, draft, None)),
        Some("connected") => links.link(GhPr::new(url, state, draft, Some(true))),
        Some("disconnected") => links.unlink(url),
        _ => {}
    }
}

fn environment_token() -> Option<String> {
    ["GITHUB_TOKEN", "GH_TOKEN"]
        .into_iter()
        .find_map(|key| env::var(key).ok().and_then(nonempty))
}

pub(crate) fn github_token() -> Option<String> {
    if let Some(token) = environment_token() {
        return Some(token);
    }
    let output = Command::new("gh")
        .args(["auth", "token", "--hostname", "github.com"])
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if output.status.success() {
        String::from_utf8(output.stdout).ok().and_then(nonempty)
    } else {
        None
    }
}

fn nonempty(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn read_cache(store: &Store, url: &str) -> Result<Option<CachedPage>> {
    let row = store
        .conn
        .query_row(
            "SELECT body,etag,fetched_at,next FROM github_cache WHERE url=?1",
            [url],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get(1)?,
                    row.get::<_, String>(2)?,
                    row.get(3)?,
                ))
            },
        )
        .optional()?;
    row.map(|(body, etag, fetched_at, next)| {
        Ok(CachedPage {
            body: serde_json::from_str(&body).context("invalid cached GitHub response")?,
            etag,
            fetched_at: fetched_at
                .parse()
                .context("invalid GitHub cache timestamp")?,
            next,
        })
    })
    .transpose()
}

fn write_cache(store: &Store, url: &str, page: &CachedPage) -> Result<()> {
    store.conn.execute(
        "INSERT INTO github_cache(url,etag,body,fetched_at,next) VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(url) DO UPDATE SET etag=excluded.etag,body=excluded.body,
         fetched_at=excluded.fetched_at,next=excluded.next
         WHERE excluded.fetched_at>=github_cache.fetched_at",
        params![
            url,
            page.etag,
            serde_json::to_string(&page.body)?,
            page.fetched_at.to_rfc3339_opts(SecondsFormat::Nanos, true),
            page.next
        ],
    )?;
    Ok(())
}

struct CachedStatus {
    /// `None` when GitHub confirmed that the issue cannot be read.
    status: Option<GhIssueStatus>,
    /// The applicant projection accounted for unreadable comments and
    /// application comments with missing authors. Older cached counts lack
    /// that coverage even when they show `truncated: false`.
    applicants_checked: bool,
    /// Absent in older caches, even when the all-history count was checked.
    application_events: Option<applications::Events>,
    /// The repository's current name when Wave still lists an older one.
    renamed: Option<String>,
    fetched_at: DateTime<Utc>,
}

impl CachedStatus {
    /// Refresh statuses that lack an applicant projection or predate the
    /// coverage check. A known bounded read keeps the normal TTL.
    fn fresh_at(&self, read: StatusRead<'_>) -> Option<DateTime<Utc>> {
        if let Some(status) = self.status.as_ref().filter(|_| read.applicants) {
            if !self.applicants_checked || status.applications.is_none() {
                return None;
            }
            if read.wave.is_some()
                && (self.application_events.is_none() || !read.covers(self.fetched_at))
            {
                return None;
            }
        }
        Some(self.fetched_at)
    }

    fn found(mut status: GhIssueStatus, fetched_at: DateTime<Utc>) -> Self {
        status.wave_applications = None;
        Self {
            applicants_checked: status.applications.is_some(),
            application_events: None,
            status: Some(status),
            renamed: None,
            fetched_at,
        }
    }

    fn missing(fetched_at: DateTime<Utc>) -> Self {
        Self {
            status: None,
            applicants_checked: false,
            application_events: None,
            renamed: None,
            fetched_at,
        }
    }

    fn result(&self, repo: &str, number: u64) -> GitHubResult {
        let own = self.renamed.as_deref().unwrap_or(repo);
        let mut result = GitHubResult {
            status: self.status.clone().map(|status| status.rederived(own)),
            as_of: Some(self.fetched_at),
            ..GitHubResult::default()
        };
        match &result.status {
            None => {
                result.missing = true;
                result.partial = true;
                result.warn(format!("GitHub issue {repo}#{number} is unavailable"));
            }
            Some(status) => {
                if let Some(doubt) = status.doubt(repo, number) {
                    result.unsettled = true;
                    result.partial = true;
                    result.warn(doubt);
                }
            }
        }
        result.without_unverified_verdict()
    }

    fn result_for(&self, repo: &str, number: u64, read: StatusRead<'_>) -> GitHubResult {
        let mut result = self.result(repo, number);
        if read.applicants && !self.applicants_checked {
            if let Some(found) = result.status.as_mut().and_then(|s| s.applications.as_mut()) {
                found.truncated = true;
            }
        } else if let Some(events) = self
            .application_events
            .as_ref()
            .filter(|_| self.fresh_at(read).is_some())
        {
            result.project_wave(read, events);
        }
        result
    }
}

impl CachedStatus {
    /// [`Self::result_for`] for a refresh that a stopped check could not make.
    /// `reasons` say why, so that a check the cache answers in full still
    /// reports that it stopped.
    fn stand_in(
        &self,
        repo: &str,
        number: u64,
        reasons: Vec<String>,
        read: StatusRead<'_>,
    ) -> GitHubResult {
        let mut result = self.result_for(repo, number, read);
        result.cached_fallback = true;
        let own = std::mem::replace(&mut result.warnings, reasons);
        result.warn(CACHED_AFTER_STOP.into());
        for warning in own {
            result.warn(warning);
        }
        result
    }
}

/// A retryable observation uses the same timestamp guard as a verdict.
/// Deleting the row would let a slower, older request restore its answer.
fn invalidate_status(store: &Store, key: &str, fetched_at: DateTime<Utc>) -> Result<()> {
    write_cache(
        store,
        key,
        &CachedPage {
            body: json!({"retry": true}),
            etag: None,
            fetched_at,
            next: None,
        },
    )
}

fn read_status(store: &Store, key: &str) -> Result<Option<CachedStatus>> {
    read_cache(store, key)?
        .filter(|page| page.body["retry"] != true)
        .map(|page| {
            let mut status: Option<GhIssueStatus> =
                serde_json::from_value(page.body["status"].clone())
                    .context("invalid cached GitHub status")?;
            if let Some(status) = &mut status {
                status.wave_applications = None;
            }
            // A malformed or incomplete event list must not turn visible
            // applicants into a certified zero. Keep the ordinary status.
            let application_events = page
                .body
                .get("application_events")
                .and_then(|events| applications::Events::deserialize(events).ok())
                .filter(|events| {
                    status
                        .as_ref()
                        .and_then(|s| s.applications.as_deref())
                        .is_some_and(|all| {
                            applications::summarize(events.iter().cloned(), all.truncated) == *all
                        })
                });
            // Older projections did not request pageInfo on closing links.
            // A full page may have hidden more PRs, even on a short timeline.
            if page.body["closing_page_checked"] != true {
                if let Some(status) = &mut status {
                    status.truncated |= status
                        .prs
                        .iter()
                        .flatten()
                        .filter(|pr| pr.closes == Some(true))
                        .count()
                        >= CLOSING_PRS as usize;
                }
            }
            Ok(CachedStatus {
                status,
                application_events,
                applicants_checked: page.body["applicants_checked"] == true,
                renamed: page.body["renamed"].as_str().map(str::to_owned),
                fetched_at: page.fetched_at,
            })
        })
        .transpose()
}

fn write_status(store: &Store, key: &str, cached: &CachedStatus) -> Result<()> {
    let mut body = json!({ "status": cached.status, "closing_page_checked": true });
    if cached.applicants_checked {
        body["applicants_checked"] = json!(true);
    }
    if let Some(events) = &cached.application_events {
        body["application_events"] = json!(events);
    }
    if let Some(renamed) = &cached.renamed {
        body["renamed"] = json!(renamed);
    }
    let page = CachedPage {
        body,
        etag: None,
        fetched_at: cached.fetched_at,
        next: None,
    };
    write_cache(store, key, &page)
}

/// Stores what a GitHub check of `repo#number` at `as_of` found, as
/// [`GitHubClient::statuses`] does; `None` records an issue GitHub cannot
/// show. Later checks within the GitHub TTL, and offline ones, read it back.
pub fn cache_status(
    store: &Store,
    repo: &str,
    number: u64,
    status: Option<&GhIssueStatus>,
    as_of: DateTime<Utc>,
) -> Result<()> {
    let cached = status.map_or_else(
        || CachedStatus::missing(as_of),
        |status| CachedStatus::found(status.clone(), as_of),
    );
    write_status(store, &status_key(repo, number)?, &cached)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use chrono::TimeDelta;
    use reqwest::header::{HeaderMap, ETAG, LINK};
    use serde_json::json;

    use super::*;
    use crate::gateway::{HostPolicy, HttpResponse, HttpTransport, TransportError};

    const ISSUE: &str = "https://api.github.com/repos/o/r/issues/17";
    const TIMELINE: &str = "https://api.github.com/repos/o/r/issues/17/timeline?per_page=100";
    const PAGE_TWO: &str = "https://api.github.com/repositories/123/issues/17/timeline?page=2";
    const GRAPHQL: &str = "https://api.github.com/graphql";
    const TTL: Duration = Duration::from_secs(1800);

    pub(super) struct Exchange {
        url: &'static str,
        conditional: Option<&'static str>,
        response: HttpResponse,
        /// The request fails before any response, with this error.
        failure: Option<&'static str>,
    }

    /// Scripted responses, the token every request must carry, and the body
    /// of each GraphQL query that was posted.
    struct Transport {
        exchanges: Mutex<VecDeque<Exchange>>,
        token: Option<&'static str>,
        posted: Arc<Mutex<Vec<Value>>>,
    }

    impl Transport {
        fn next(&self, url: &Url) -> Exchange {
            let exchange = self
                .exchanges
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected GitHub request");
            assert_eq!(url.as_str(), exchange.url);
            exchange
        }
    }

    impl HttpTransport for Transport {
        fn get(
            &self,
            request: &GetRequest,
            url: &Url,
            _: Duration,
        ) -> std::result::Result<HttpResponse, TransportError> {
            let exchange = self.next(url);
            assert_eq!(request.etag.as_deref(), exchange.conditional);
            assert_eq!(request.bearer_token.as_deref(), self.token);
            assert_eq!(
                request.accept.as_deref(),
                Some("application/vnd.github+json")
            );
            exchange.outcome()
        }

        fn post_graphql(
            &self,
            request: &GraphQlRequest,
            url: &Url,
            _: Duration,
        ) -> std::result::Result<HttpResponse, TransportError> {
            let exchange = self.next(url);
            assert_eq!(Some(request.bearer_token.as_str()), self.token);
            self.posted
                .lock()
                .unwrap()
                .push(serde_json::from_slice(&request.body).unwrap());
            exchange.outcome()
        }
    }

    impl Exchange {
        fn outcome(self) -> std::result::Result<HttpResponse, TransportError> {
            match self.failure {
                Some(failure) => Err(TransportError {
                    error: anyhow::anyhow!(failure),
                    retryable: false,
                }),
                None => Ok(self.response),
            }
        }

        /// The same request, answered by a connection that cannot be made.
        fn unreachable(self) -> Self {
            Self {
                failure: Some("connection refused"),
                ..self
            }
        }
    }

    pub(super) fn exchange(
        url: &'static str,
        status: u16,
        conditional: Option<&'static str>,
        etag: Option<&'static str>,
        link: Option<String>,
        body: Value,
    ) -> Exchange {
        let mut headers = HeaderMap::new();
        if let Some(etag) = etag {
            headers.insert(ETAG, etag.parse().unwrap());
        }
        if let Some(link) = link {
            headers.insert(LINK, link.parse().unwrap());
        }
        Exchange {
            url,
            conditional,
            response: HttpResponse {
                status,
                headers,
                body: serde_json::to_vec(&body).unwrap(),
            },
            failure: None,
        }
    }

    /// A GraphQL query refused with `status`, and how long to stay away.
    pub(super) fn refused(status: u16, retry_after: Option<u64>) -> Exchange {
        let mut exchange = exchange(GRAPHQL, status, None, None, None, json!({}));
        if let Some(seconds) = retry_after {
            let headers = &mut exchange.response.headers;
            headers.insert(header::RETRY_AFTER, seconds.into());
        }
        exchange
    }

    /// The response to one GraphQL query.
    pub(super) fn graphql(body: Value) -> Exchange {
        exchange(GRAPHQL, 200, None, None, None, body)
    }

    pub(super) struct Scripted {
        pub(super) client: GitHubClient,
        posted: Arc<Mutex<Vec<Value>>>,
    }

    impl Scripted {
        pub(super) fn requests(&self) -> u32 {
            self.client.gateway.metrics().requests
        }

        /// The query text and variables of the `index`-th GraphQL request.
        pub(super) fn posted(&self, index: usize) -> (String, Value) {
            let body = self.posted.lock().unwrap()[index].clone();
            (
                body["query"].as_str().unwrap().to_owned(),
                body["variables"].clone(),
            )
        }

        fn statuses(
            &self,
            store: &Store,
            issues: &[(&str, u64)],
            freshness: Freshness,
            now: DateTime<Utc>,
        ) -> Result<StatusBatch> {
            let issues: Vec<_> = issues
                .iter()
                .map(|(repo, number)| Some(((*repo).to_owned(), *number)))
                .collect();
            self.client.statuses(store, &issues, freshness, now)
        }
    }

    pub(super) fn scripted(
        budget: u32,
        token: Option<&'static str>,
        exchanges: impl Into<VecDeque<Exchange>>,
    ) -> Result<Scripted> {
        let posted = Arc::new(Mutex::new(Vec::new()));
        let gateway = Arc::new(Gateway::with_transport(
            budget,
            HostPolicy::default(),
            Transport {
                exchanges: Mutex::new(exchanges.into()),
                token,
                posted: Arc::clone(&posted),
            },
        )?);
        let client = GitHubClient::with_token(gateway, TTL, token.map(str::to_owned));
        Ok(Scripted { client, posted })
    }

    fn client(exchanges: impl Into<VecDeque<Exchange>>) -> Result<GitHubClient> {
        Ok(scripted(20, Some("fixture-token"), exchanges)?.client)
    }

    fn time() -> DateTime<Utc> {
        "2026-11-24T12:00:00Z".parse().unwrap()
    }

    fn pr(number: u64, state: &str, draft: bool) -> Value {
        json!({
            "__typename": "PullRequest",
            "url": format!("https://github.com/o/r/pull/{number}"),
            "state": state,
            "isDraft": draft,
        })
    }

    /// An `issue` node as the batch query selects it.
    fn node(state: &str, assignees: &[&str], closing: Value, timeline: Value) -> Value {
        json!({
            "state": state,
            "assignees": {"nodes": assignees.iter().map(|login| json!({"login": login})).collect::<Vec<_>>()},
            "closedByPullRequestsReferences": {"nodes": closing},
            "timelineItems": {"pageInfo": {"hasPreviousPage": false}, "nodes": timeline},
        })
    }

    fn untouched() -> Value {
        node("OPEN", &[], json!([]), json!([]))
    }

    #[test]
    fn closing_link_pagination_is_independent_of_timeline_coverage() -> Result<()> {
        let mut issue = untouched();
        let closing: Vec<_> = (1..=CLOSING_PRS).map(|id| json!({
            "url": format!("https://github.com/o/r/pull/{id}"), "state":"MERGED", "isDraft":false
        })).collect();
        issue["closedByPullRequestsReferences"] =
            json!({"nodes":closing,"pageInfo":{"hasNextPage":true}});
        let truncated = parse_issue("o/r", &issue).unwrap();
        assert!(truncated.truncated);
        assert_eq!(truncated.available, None);
        issue["closedByPullRequestsReferences"]["pageInfo"]["hasNextPage"] = json!(false);
        let complete = parse_issue("o/r", &issue).unwrap();
        assert_eq!(complete.available, Some(true));
        let store = Store::memory()?;
        cache_status(&store, "o/r", 17, Some(&complete), time())?;
        let key = status_key("o/r", 17)?;
        assert!(
            !read_status(&store, &key)?
                .unwrap()
                .status
                .unwrap()
                .truncated
        );
        write_cache(
            &store,
            &key,
            &CachedPage {
                body: json!({"status": complete}),
                etag: None,
                fetched_at: time() + TimeDelta::seconds(1),
                next: None,
            },
        )?;
        let old = read_status(&store, &key)?.unwrap().result("o/r", 17);
        assert!(old.status.unwrap().truncated);
        Ok(())
    }

    #[test]
    fn paged_rest_stops_asking_after_a_fetched_issue_and_cached_lookahead() -> Result<()> {
        let store = Store::memory()?;
        let free = GhIssueStatus::new("o/r", "open", [], []);
        cache_status(&store, "o/r", 18, Some(&free), time())?;
        let github = scripted(
            10,
            None,
            [
                exchange(ISSUE, 200, None, None, None, json!({"state":"open"})),
                exchange(TIMELINE, 200, None, None, None, json!([])),
            ],
        )?;
        let issues = [17, 18, 19].map(|n| Some(("o/r".to_owned(), n)));
        let batch = github.client.statuses_for_page(
            &store,
            &issues,
            Freshness::Default,
            time(),
            Some(2),
        )?;
        assert_eq!(batch.results.len(), 2);
        assert!(batch.results.iter().all(GitHubResult::verified));
        assert_eq!(github.requests(), 2);
        Ok(())
    }

    #[test]
    fn github_pagination_and_conditional_cache_preserve_prs() -> Result<()> {
        let store = Store::memory()?;
        let first = "\"issue\"";
        let second = "W/\"timeline-1\"";
        let third = "\"timeline-2\"";
        let link = format!("<{PAGE_TWO}>; rel=\"next\", <{PAGE_TWO}>; rel=\"last\"");
        let cross_reference = json!({
            "event": "cross-referenced",
            "source": {"issue": {"pull_request": {"html_url": "https://github.com/o/r/pull/25"}}}
        });
        let older_pr = json!({
            "event": "connected",
            "subject": {"pull_request": {"html_url": "https://github.com/o/r/pull/24"}}
        });
        let recent_pr = json!({
            "event": "cross-referenced",
            "source": {"issue": {"pull_request": {"html_url": "https://github.com/other/r/pull/55"}}}
        });
        let client = client([
            exchange(
                ISSUE,
                200,
                None,
                Some(first),
                None,
                json!({"state": "open", "assignees": [{"login":"b"}, {"login":"a"}], "assignee":{"login":"a"}}),
            ),
            exchange(
                TIMELINE,
                200,
                None,
                Some(second),
                Some(link),
                json!([cross_reference, older_pr]),
            ),
            exchange(
                PAGE_TWO,
                200,
                None,
                Some(third),
                None,
                json!([
                    {"event":"disconnected","subject":older_pr["subject"]},
                    recent_pr, cross_reference,
                    {"event":"cross-referenced","source":{"issue":{"html_url":"https://github.com/o/r/issues/18"}}}
                ]),
            ),
            exchange(ISSUE, 304, Some(first), None, None, Value::Null),
            exchange(TIMELINE, 304, Some(second), None, None, Value::Null),
            exchange(PAGE_TWO, 304, Some(third), None, None, Value::Null),
        ])?;
        let start = time();
        let first = client.issue_status(&store, "O/R", 17, Freshness::Default, start)?;
        let status = first.status.as_ref().unwrap();
        assert_eq!(status.state, "open");
        assert_eq!(status.assignees, ["a", "b"]);
        assert_eq!(
            status.linked_prs,
            [
                "https://github.com/o/r/pull/25",
                "https://github.com/other/r/pull/55"
            ]
        );
        assert_eq!(first.as_of, Some(start));
        assert!(!first.partial);
        assert!(first.warnings.is_empty());

        let ten_minutes = start + TimeDelta::minutes(10);
        let cached = client.issue_status(&store, "o/r", 17, Freshness::Default, ten_minutes)?;
        assert_eq!(cached.status, first.status);
        assert_eq!(cached.as_of, first.as_of);
        assert_eq!(client.gateway.metrics().requests, 3);

        let forced = client.issue_status(&store, "o/r", 17, Freshness::Fresh, ten_minutes)?;
        assert_eq!(forced.status, first.status);
        assert_eq!(forced.as_of, Some(ten_minutes));
        assert_eq!(client.gateway.metrics().not_modified, 3);

        let older = start + TimeDelta::hours(1);
        let offline = client.issue_status(&store, "o/r", 17, Freshness::Offline, older)?;
        assert_eq!(offline.status, first.status);
        assert_eq!(offline.as_of, forced.as_of);
        assert!(!offline.partial);
        assert!(offline.warnings[0].contains("stale GitHub cache"));
        assert_eq!(client.gateway.metrics().requests, 6);
        Ok(())
    }

    #[test]
    fn github_does_not_follow_cross_origin_pagination() -> Result<()> {
        let store = Store::memory()?;
        let client = client([
            exchange(ISSUE, 200, None, None, None, json!({"state":"open"})),
            exchange(
                TIMELINE,
                200,
                None,
                None,
                Some("<https://example.com/untrusted/timeline>; rel=\"next\"".into()),
                json!([]),
            ),
        ])?;
        let result = client.issue_status(&store, "o/r", 17, Freshness::Default, time())?;
        assert!(result.partial);
        assert!(result.status.is_none());
        assert_eq!(
            result.warnings,
            ["GitHub supplied an invalid timeline pagination link"]
        );
        assert_eq!(client.gateway.metrics().requests, 2);
        Ok(())
    }

    #[test]
    fn github_caches_confirmed_missing_issue_without_timeline_request() -> Result<()> {
        let store = Store::memory()?;
        let client = client([exchange(ISSUE, 404, None, None, None, Value::Null)])?;
        let start = time();
        let result = client.issue_status(&store, "o/r", 17, Freshness::Default, start)?;
        assert!(result.partial);
        assert!(result.status.is_none());
        assert!(result.warnings[0].contains("o/r#17 is unavailable"));
        let cached = client.issue_status(
            &store,
            "o/r",
            17,
            Freshness::Default,
            start + TimeDelta::seconds(1),
        )?;
        assert_eq!(cached.warnings, result.warnings);
        assert_eq!(cached.as_of, result.as_of);
        assert_eq!(client.gateway.metrics().requests, 1);
        Ok(())
    }

    #[test]
    fn rest_fallback_without_a_token_warns_and_records_pull_request_states() -> Result<()> {
        let store = Store::memory()?;
        let source = |repo: &str, number: u64, issue: Value| {
            let mut issue = issue;
            issue["pull_request"]["html_url"] =
                json!(format!("https://github.com/{repo}/pull/{number}"));
            json!({"event": "cross-referenced", "source": {"issue": issue}})
        };
        let linked = |event: &str, number: u64| {
            let url = format!("https://github.com/o/r/pull/{number}");
            json!({"event": event, "subject": {"state": "open", "pull_request": {"html_url": url}}})
        };
        let github = scripted(
            20,
            None,
            [
                exchange(ISSUE, 200, None, None, None, json!({"state": "open"})),
                exchange(
                    TIMELINE,
                    200,
                    None,
                    None,
                    None,
                    json!([
                        source("o/r", 30, json!({"state": "open", "draft": true})),
                        source(
                            "o/r",
                            31,
                            json!({"state": "closed", "pull_request": {"merged_at": "2026-11-01T00:00:00Z"}})
                        ),
                        source(
                            "o/r",
                            32,
                            json!({"state": "closed", "pull_request": {"merged_at": null}})
                        ),
                        source("else/where", 7, json!({"state": "open"})),
                        // Unlinking removes the manual link only: a pull
                        // request that also mentions the issue still does.
                        source("o/r", 33, json!({"state": "open"})),
                        linked("connected", 33),
                        linked("disconnected", 33),
                        linked("connected", 34),
                        linked("disconnected", 34),
                    ]),
                ),
            ],
        )?;
        let start = time();
        let batch = github.statuses(&store, &[("o/r", 17)], Freshness::Default, start)?;
        let result = &batch.results[0];
        assert_eq!(result.warnings, [UNAUTHENTICATED, TOKEN_HINT]);
        assert!(TOKEN_HINT.contains("100 times cheaper"));
        assert!(result.verified() && !batch.budget_exhausted);
        let status = result.status.as_ref().unwrap();
        let facts: Vec<_> = status
            .prs
            .as_ref()
            .unwrap()
            .iter()
            .map(|pr| {
                (
                    pr.label(Some("o/r")),
                    pr.state.as_str(),
                    pr.draft,
                    pr.closes,
                    pr.claims,
                )
            })
            .collect();
        assert_eq!(
            facts,
            [
                ("else/where#7".to_owned(), "open", false, None, false),
                ("#30".to_owned(), "open", true, None, true),
                ("#31".to_owned(), "merged", false, None, false),
                ("#32".to_owned(), "closed", false, None, false),
                ("#33".to_owned(), "open", false, None, true),
            ]
        );
        // The list 0.3.1 kept drops a pull request whenever it is unlinked.
        assert_eq!(
            status.linked_prs,
            [
                "https://github.com/else/where/pull/7",
                "https://github.com/o/r/pull/30",
                "https://github.com/o/r/pull/31",
                "https://github.com/o/r/pull/32",
            ]
        );
        // The pull request elsewhere might close the issue, but one in the
        // repository already takes it, so the answer is known.
        assert_eq!(status.available, Some(false));
        assert_eq!(status.taken_by, Some(TakenBy::ReferencingPr));
        assert_eq!(
            status.verdict(Some("o/r")).as_deref(),
            Some("taken: open draft PR #30 mentions this issue")
        );
        assert_eq!(github.requests(), 2);

        // The status is cached per issue, so a later run asks nothing.
        let later = start + TimeDelta::minutes(5);
        let cached = github.statuses(&store, &[("O/R", 17)], Freshness::Default, later)?;
        assert_eq!(cached.results[0].status, result.status);
        assert_eq!(cached.results[0].as_of, Some(start));
        assert!(cached.results[0].warnings.is_empty());
        assert_eq!(github.requests(), 2);
        Ok(())
    }

    #[test]
    fn rest_fallback_stops_at_the_request_budget() -> Result<()> {
        let store = Store::memory()?;
        let github = scripted(
            2,
            None,
            [
                exchange(ISSUE, 200, None, None, None, json!({"state": "open"})),
                exchange(TIMELINE, 200, None, None, None, json!([])),
            ],
        )?;
        let issues = [("o/r", 17), ("o/r", 18), ("o/r", 19)];
        let batch = github.statuses(&store, &issues, Freshness::Default, time())?;
        assert!(batch.budget_exhausted);
        assert!(batch.results[0].verified());
        assert!(!batch.results[1].verified() && !batch.results[2].verified());
        assert_eq!(
            batch.results[1].warnings,
            [UNAUTHENTICATED, TOKEN_HINT, BUDGET_WARNING]
        );
        assert_eq!(batch.results[2].warnings, [BUDGET_WARNING]);
        assert_eq!(github.requests(), 2);

        // Past the TTL the refresh fails, and the stale pages are all there
        // is: the facts stay, the verdict does not.
        let later = time() + TimeDelta::hours(2);
        let stale = github.statuses(&store, &[("o/r", 17)], Freshness::Default, later)?;
        let result = &stale.results[0];
        assert!(stale.budget_exhausted && !result.verified() && result.partial);
        let status = result.status.as_ref().unwrap();
        assert_eq!(status.state, "open");
        assert_eq!((status.available, status.taken_by), (None, None));
        assert_eq!(
            status.verdict(None).as_deref(),
            Some("unknown (see warnings)")
        );
        assert!(result.warnings.contains(&BUDGET_WARNING.to_owned()));
        assert_eq!(github.requests(), 2);
        Ok(())
    }

    #[test]
    fn rest_fallback_never_calls_an_issue_available_while_an_outside_pull_request_might_close_it(
    ) -> Result<()> {
        const OTHER: &str = "https://api.github.com/repos/o/r/issues/18";
        const OTHER_TIMELINE: &str =
            "https://api.github.com/repos/o/r/issues/18/timeline?per_page=100";
        let store = Store::memory()?;
        // REST lists the cross-reference but not whether it closes the issue.
        let mention = |state: &str, merged: Value| {
            json!([{"event": "cross-referenced", "source": {"issue": {
                "state": state,
                "pull_request": {
                    "html_url": "https://github.com/else/where/pull/7",
                    "merged_at": merged,
                },
            }}}])
        };
        let open = json!({"state": "open", "assignees": []});
        let github = scripted(
            20,
            None,
            [
                exchange(ISSUE, 200, None, None, None, open.clone()),
                // "Fixes o/r#17" in an open pull request of another repository.
                exchange(
                    TIMELINE,
                    200,
                    None,
                    None,
                    None,
                    mention("open", Value::Null),
                ),
                exchange(OTHER, 200, None, None, None, open),
                exchange(
                    OTHER_TIMELINE,
                    200,
                    None,
                    None,
                    None,
                    mention("closed", json!("2026-11-01T00:00:00Z")),
                ),
            ],
        )?;
        let batch = github.statuses(
            &store,
            &[("o/r", 17), ("o/r", 18)],
            Freshness::Default,
            time(),
        )?;
        let unknown = &batch.results[0];
        assert!(!unknown.verified() && unknown.partial);
        let status = unknown.status.as_ref().unwrap();
        assert_eq!((status.available, status.taken_by), (None, None));
        assert_eq!(
            status.verdict(Some("o/r")).as_deref(),
            Some("unknown: open PR else/where#7 may close this issue")
        );
        assert_eq!(
            unknown.warnings,
            [
                UNAUTHENTICATED,
                TOKEN_HINT,
                "GitHub does not say without a token whether open PR else/where#7 closes o/r#17; set GITHUB_TOKEN or GH_TOKEN, or run `gh auth login`, to find out",
            ]
        );
        // A merged pull request elsewhere leaves nothing open.
        let free = &batch.results[1];
        assert!(free.verified());
        assert_eq!(free.status.as_ref().unwrap().available, Some(true));
        assert_eq!(github.requests(), 4);

        // The unknown is not cached as an answer: a run with a token asks
        // GitHub, which then says what the pull request does.
        let closing = json!({
            "__typename": "PullRequest", "url": "https://github.com/else/where/pull/7",
            "state": "OPEN", "isDraft": false,
        });
        let with_token = scripted(
            20,
            Some("fixture-token"),
            [graphql(json!({"data": {"r0": {
                "i17": node("OPEN", &[], json!([closing]), json!([
                    {"__typename": "CrossReferencedEvent", "willCloseTarget": true, "source": closing},
                ])),
            }}}))],
        )?;
        let batch = with_token.statuses(
            &store,
            &[("o/r", 17), ("o/r", 18)],
            Freshness::Default,
            time(),
        )?;
        assert_eq!(with_token.requests(), 1);
        assert_eq!(with_token.posted(0).0.matches(":issue(").count(), 1);
        assert!(batch.results[0].verified());
        let status = batch.results[0].status.as_ref().unwrap();
        assert_eq!(status.taken_by, Some(TakenBy::ClosingPr));
        assert_eq!(
            status.verdict(Some("o/r")).as_deref(),
            Some("taken: open PR else/where#7")
        );

        // A stored record that leaves the question open is not an answer
        // either, whoever wrote it.
        let pull = GhPr::new("https://github.com/else/where/pull/7", "open", false, None);
        let mut stored = GhIssueStatus::new("o/r", "open", [], [pull]);
        assert_eq!(stored.available, None);
        stored.available = Some(true);
        cache_status(&store, "o/r", 19, Some(&stored), time())?;
        let read = with_token.statuses(&store, &[("o/r", 19)], Freshness::Default, time())?;
        assert!(!read.results[0].verified());
        assert_eq!(read.results[0].status.as_ref().unwrap().available, None);
        assert_eq!(with_token.requests(), 1);
        Ok(())
    }

    #[test]
    fn batch_query_aliases_issues_and_keeps_names_out_of_the_query_text() {
        let hostile = "own\"){evil}/na$me";
        let (body, aliases) = batch_query(&[("O/R", 17), ("o/r", 3), (hostile, 1), ("O/r", 17)]);
        let alias = |repo: &str, issue: &str| (repo.to_owned(), issue.to_owned());
        assert_eq!(
            aliases,
            [
                alias("r0", "i17"),
                alias("r0", "i3"),
                alias("r1", "i1"),
                alias("r0", "i17")
            ]
        );
        let query = body["query"].as_str().unwrap();
        assert!(
            query.starts_with(
                "query($o0:String!,$n0:String!,$o1:String!,$n1:String!){\
                 r0:repository(owner:$o0,name:$n0){nameWithOwner i3:issue(number:3){...S} i17:issue(number:17){...S} }\
                 r1:repository(owner:$o1,name:$n1){nameWithOwner i1:issue(number:1){...S} }} fragment S on Issue{"
            ),
            "{query}"
        );
        // Names are data: they appear in the variables only.
        assert!(!query.contains("evil") && !query.contains("na$me") && !query.contains("o/r"));
        assert_eq!(
            body["variables"],
            json!({"o0": "o", "n0": "r", "o1": "own\"){evil}", "n1": "na$me"})
        );
        assert_eq!(query.matches('{').count(), query.matches('}').count());
        for field in [
            "state assignees(first:20){nodes{login}}",
            "closedByPullRequestsReferences(first:25,includeClosedPrs:true,orderByState:true){pageInfo{hasNextPage} nodes{url state isDraft}}",
            "timelineItems(last:100,itemTypes:[CROSS_REFERENCED_EVENT,CONNECTED_EVENT,DISCONNECTED_EVENT]){pageInfo{hasPreviousPage} nodes{",
            "...on CrossReferencedEvent{willCloseTarget source{__typename ...on PullRequest{url state isDraft}}}",
            "...on ConnectedEvent{subject{__typename ...on PullRequest{url state isDraft}}}",
            "...on DisconnectedEvent{subject{__typename ...on PullRequest{url}}}",
        ] {
            assert!(query.contains(field), "{field}\n{query}");
        }
    }

    #[test]
    fn one_graphql_request_checks_many_issues_and_caches_each() -> Result<()> {
        let store = Store::memory()?;
        let closing = pr(40, "OPEN", true);
        let github = scripted(
            20,
            Some("fixture-token"),
            [
                graphql(json!({"data": {
                    "r0": {
                        "i1": untouched(),
                        "i2": node("OPEN", &[], json!([closing]), json!([
                            {"__typename": "CrossReferencedEvent", "willCloseTarget": true, "source": pr(40, "OPEN", true)},
                            {"__typename": "CrossReferencedEvent", "willCloseTarget": false,
                             "source": {"__typename": "Issue"}},
                        ])),
                        "i3": node("OPEN", &["zed", "amy"], json!([]), json!([])),
                    },
                    "r1": {"i1": node("CLOSED", &[], json!([pr(9, "MERGED", false)]), json!([]))},
                }})),
                graphql(json!({"data": {"r0": {"i5": untouched()}}})),
                graphql(json!({"data": {"r0": {"i1": node("CLOSED", &[], json!([]), json!([]))}}})),
                graphql(json!({"data": {"r0": {"i3": untouched()}}})),
            ],
        )?;
        let issues = [("O/R", 1), ("o/r", 2), ("o/r", 3), ("x/y", 1), ("o/r", 2)];
        let start = time();
        let batch = github.statuses(&store, &issues, Freshness::Default, start)?;
        assert_eq!(github.requests(), 1);
        let (query, variables) = github.posted(0);
        assert_eq!(
            variables,
            json!({"o0": "o", "n0": "r", "o1": "x", "n1": "y"})
        );
        assert_eq!(query.matches(":issue(").count(), 4);
        let verdicts: Vec<_> = batch
            .results
            .iter()
            .map(|result| {
                assert!(result.verified() && result.warnings.is_empty());
                assert_eq!(result.as_of, Some(start));
                result
                    .status
                    .as_ref()
                    .unwrap()
                    .verdict(Some("o/r"))
                    .unwrap()
            })
            .collect();
        assert_eq!(
            verdicts,
            [
                "available on GitHub",
                "taken: open draft PR #40",
                "taken: assigned to amy, zed",
                "taken: closed on GitHub",
                "taken: open draft PR #40",
            ]
        );
        let second = batch.results[1].status.as_ref().unwrap();
        assert_eq!(second.linked_prs, ["https://github.com/o/r/pull/40"]);
        assert_eq!(
            second.prs.as_deref(),
            Some(
                &[GhPr {
                    claims: true,
                    ..GhPr::new("https://github.com/o/r/pull/40", "open", true, Some(true))
                }][..]
            )
        );
        assert_eq!(
            serde_json::to_value(second)?,
            json!({
                "state": "open", "assignees": [],
                "linked_prs": ["https://github.com/o/r/pull/40"],
                "prs": [{"url": "https://github.com/o/r/pull/40", "state": "open",
                         "draft": true, "closes": true, "claims": true}],
                "available": false, "taken_by": "closing_pr",
            })
        );

        // Within the TTL only an issue that is not cached is asked for.
        let later = start + TimeDelta::minutes(29);
        let overlap =
            github.statuses(&store, &[("o/r", 2), ("o/r", 5)], Freshness::Default, later)?;
        assert_eq!(github.requests(), 2);
        assert_eq!(github.posted(1).0.matches(":issue(").count(), 1);
        assert!(github.posted(1).0.contains("i5:issue(number:5)"));
        assert_eq!(overlap.results[0].as_of, Some(start));
        assert_eq!(overlap.results[1].as_of, Some(later));
        let pending = |freshness, now| {
            github.client.pending(
                &store,
                &[
                    Some(("o/r".to_owned(), 1)),
                    Some(("o/r".to_owned(), 6)),
                    None,
                ],
                freshness,
                now,
            )
        };
        let known = pending(Freshness::Default, later)?;
        assert_eq!((known.fetch, known.cached, known.requests()), (1, 1, 1));
        assert_eq!(pending(Freshness::Fresh, later)?.fetch, 2);
        assert_eq!(pending(Freshness::Offline, later)?.requests(), 0);
        assert_eq!(github.requests(), 2);

        // --fresh asks again; --offline never does, and says when it is stale.
        let fresh = github.statuses(&store, &[("o/r", 1)], Freshness::Fresh, later)?;
        assert_eq!(github.requests(), 3);
        assert_eq!(fresh.results[0].status.as_ref().unwrap().state, "closed");
        let expired = start + TimeDelta::hours(2);
        // Past the TTL a cached status is asked for again.
        assert_eq!(pending(Freshness::Default, expired)?.fetch, 2);
        let again = github.statuses(&store, &[("o/r", 3)], Freshness::Default, expired)?;
        assert_eq!(github.requests(), 4);
        assert_eq!(again.results[0].as_of, Some(expired));
        assert!(again.results[0]
            .status
            .as_ref()
            .unwrap()
            .assignees
            .is_empty());
        let offline = github.statuses(
            &store,
            &[("o/r", 1), ("o/r", 8)],
            Freshness::Offline,
            expired,
        )?;
        assert_eq!(github.requests(), 4);
        assert_eq!(offline.results[0].as_of, Some(later));
        assert!(offline.results[0].verified());
        assert!(offline.results[0].warnings[0].contains("stale GitHub cache"));
        assert!(!offline.results[1].verified());
        assert_eq!(
            offline.results[1].warnings,
            ["no cached GitHub response in offline mode"]
        );
        Ok(())
    }

    #[test]
    fn graphql_pr_field_failure_preserves_decisive_issue_facts_in_cache() -> Result<()> {
        for (state, names, reason) in [
            ("CLOSED", vec![], TakenBy::Closed),
            ("OPEN", vec!["sam"], TakenBy::Assignee),
        ] {
            let store = Store::memory()?;
            cache_status(
                &store,
                "o/r",
                17,
                Some(&GhIssueStatus::new("o/r", "open", [], [])),
                time(),
            )?;
            let mut issue = node(state, &names, json!([]), json!([]));
            issue["timelineItems"] = Value::Null;
            let github = scripted(
                1,
                Some("token"),
                [graphql(json!({
                    "data":{"r0":{"i17":issue}},
                    "errors":[{"path":["r0","i17","timelineItems"],"message":"timeline unavailable"}],
                }))],
            )?;
            let now = time() + TimeDelta::minutes(1);
            for mode in [Freshness::Fresh, Freshness::Offline] {
                let result = &github.statuses(&store, &[("o/r", 17)], mode, now)?.results[0];
                assert!(result.verified());
                let status = result.status.as_ref().unwrap();
                assert_eq!(status.available, Some(false));
                assert_eq!(status.taken_by, Some(reason));
                assert!(status.truncated && status.prs.is_none());
                assert_eq!(result.as_of, Some(now));
            }
            assert_eq!(github.requests(), 1);
        }
        Ok(())
    }

    #[test]
    fn errors_for_one_alias_do_not_fail_the_rest_of_the_batch() -> Result<()> {
        let store = Store::memory()?;
        let not_found = |path: Value| json!({"type": "NOT_FOUND", "path": path, "message": "Could not resolve"});
        let github = scripted(
            20,
            Some("fixture-token"),
            [
                graphql(json!({
                    "data": {
                        "r0": {"i1": untouched(), "i2": null, "i3": untouched(), "i4": {"state": "OPEN"}},
                        "r1": null,
                        "r2": null,
                    },
                    "errors": [
                        not_found(json!(["r0", "i2"])),
                        {"type": "SERVICE_UNAVAILABLE", "path": ["r0", "i3", "timelineItems"], "message": "try\nlater"},
                        not_found(json!(["r1"])),
                        {"type": "FORBIDDEN", "path": ["r2"], "message": "SAML enforcement"},
                    ],
                })),
                graphql(
                    json!({"data": {"r0": {"i3": untouched(), "i4": untouched()}, "r1": {"i2": untouched()}}}),
                ),
            ],
        )?;
        let issues = [
            ("o/r", 1),
            ("o/r", 2),
            ("o/r", 3),
            ("o/r", 4),
            ("gone/repo", 1),
            ("locked/repo", 2),
        ];
        let start = time();
        let batch = github.statuses(&store, &issues, Freshness::Default, start)?;
        let warnings: Vec<_> = batch
            .results
            .iter()
            .map(|result| (result.verified(), result.warnings.join("|")))
            .collect();
        let expect = |verified: bool, warning: &str| (verified, warning.to_owned());
        assert_eq!(
            warnings,
            [
                expect(true, ""),
                expect(false, "GitHub issue o/r#2 is unavailable"),
                expect(
                    false,
                    "GitHub could not check o/r#3: try later (SERVICE_UNAVAILABLE)"
                ),
                expect(false, "GitHub returned unexpected content for o/r#4"),
                expect(false, "GitHub issue gone/repo#1 is unavailable"),
                expect(
                    false,
                    "GitHub could not check locked/repo#2: SAML enforcement (FORBIDDEN)"
                ),
            ]
        );
        assert!(!batch.budget_exhausted);

        // Confirmed absences are cached; failures are asked again.
        let again = github.statuses(
            &store,
            &issues,
            Freshness::Default,
            start + TimeDelta::minutes(1),
        )?;
        assert_eq!(github.requests(), 2);
        let (query, variables) = github.posted(1);
        assert_eq!(query.matches(":issue(").count(), 3);
        assert_eq!(
            variables,
            json!({"o0": "o", "n0": "r", "o1": "locked", "n1": "repo"})
        );
        assert_eq!(again.results[1].warnings, batch.results[1].warnings);
        assert_eq!(again.results[4].as_of, Some(start));
        assert!(again.results[2].verified() && again.results[3].verified());
        assert!(again.results[5].verified());
        Ok(())
    }

    #[test]
    fn invalid_references_fail_alone_without_a_request() -> Result<()> {
        let store = Store::memory()?;
        let github = scripted(
            20,
            Some("fixture-token"),
            [graphql(json!({"data": {"r0": {"i1": untouched()}}}))],
        )?;
        let issues = [
            Some(("not an owner/repo".to_owned(), 77)),
            None,
            Some(("o/r".to_owned(), 0)),
            // More than a GraphQL integer holds.
            Some(("o/r".to_owned(), 3_000_000_000)),
            Some(("o/r".to_owned(), 1)),
        ];
        let batch = github
            .client
            .statuses(&store, &issues, Freshness::Default, time())?;
        assert_eq!(github.requests(), 1);
        assert_eq!(github.posted(0).1, json!({"o0": "o", "n0": "r"}));
        let warnings: Vec<_> = batch
            .results
            .iter()
            .map(|result| result.warnings.join("|"))
            .collect();
        assert_eq!(
            warnings,
            [
                "GitHub enrichment failed: invalid GitHub repository name",
                "Wave issue has no GitHub repository or issue number",
                "GitHub enrichment failed: GitHub issue number must be positive",
                "GitHub enrichment failed: GitHub issue number is out of range",
                "",
            ]
        );
        assert!(batch.results[..4].iter().all(|result| !result.verified()));
        assert!(batch.results[4].verified());
        assert_eq!(github.posted(0).0.matches(":issue(").count(), 1);
        Ok(())
    }

    #[test]
    fn budget_exhaustion_mid_check_leaves_the_rest_unverified() -> Result<()> {
        let store = Store::memory()?;
        let first: Map<String, Value> = (1..=BATCH_SIZE)
            .map(|number| (format!("i{number}"), untouched()))
            .collect();
        let github = scripted(
            1,
            Some("fixture-token"),
            [graphql(json!({"data": {"r0": first}}))],
        )?;
        let issues: Vec<_> = (1..=BATCH_SIZE as u64 + 50)
            .map(|number| ("o/r", number))
            .collect();
        let batch = github.statuses(&store, &issues, Freshness::Default, time())?;
        assert!(batch.budget_exhausted);
        assert_eq!(github.requests(), 1);
        assert_eq!(github.posted(0).0.matches(":issue(").count(), BATCH_SIZE);
        let (checked, rest) = batch.results.split_at(BATCH_SIZE);
        assert!(checked.iter().all(GitHubResult::verified));
        assert!(rest
            .iter()
            .all(|result| !result.verified() && result.warnings == [BUDGET_WARNING]));
        assert!(BUDGET_WARNING.contains("--max-requests"));

        // The next run continues with what is not cached yet.
        let rest: Map<String, Value> = (BATCH_SIZE + 1..=BATCH_SIZE + 50)
            .map(|number| (format!("i{number}"), untouched()))
            .collect();
        let resumed = scripted(
            1,
            Some("fixture-token"),
            [graphql(json!({"data": {"r0": rest}}))],
        )?;
        let batch = resumed.statuses(&store, &issues, Freshness::Default, time())?;
        assert!(!batch.budget_exhausted && batch.results.iter().all(GitHubResult::verified));
        assert_eq!(resumed.posted(0).0.matches(":issue(").count(), 50);
        Ok(())
    }

    #[test]
    fn rate_limits_stop_the_check_instead_of_hammering_github() -> Result<()> {
        let issues: Vec<_> = (1..=BATCH_SIZE as u64 + 1)
            .map(|number| ("o/r", number))
            .collect();

        // The primary limit arrives as a 200 response with an error.
        let store = Store::memory()?;
        let mut limited = graphql(json!({
            "errors": [{"type": "RATE_LIMITED", "message": "API rate limit exceeded"}],
        }));
        limited
            .response
            .headers
            .insert("x-ratelimit-reset", "1795521600".parse().unwrap());
        let github = scripted(20, Some("fixture-token"), [limited])?;
        let batch = github.statuses(&store, &issues, Freshness::Default, time())?;
        assert_eq!(github.requests(), 1);
        assert!(!batch.budget_exhausted);
        assert!(batch.results.iter().all(|result| !result.verified()));
        assert_eq!(
            batch.results[0].warnings,
            ["GitHub's rate limit is used up until 2026-11-24T12:00:00Z; the check stopped"]
        );
        // One reason for every issue the check did not reach.
        assert_eq!(
            batch.results[BATCH_SIZE].warnings,
            batch.results[0].warnings
        );
        // Later calls of the same run do not ask either.
        let again = github.statuses(&store, &[("o/r", 500)], Freshness::Default, time())?;
        assert!(!again.results[0].verified() && !again.budget_exhausted);
        assert_eq!(again.results[0].warnings, batch.results[0].warnings);
        assert_eq!(github.requests(), 1);

        // A 403 with a far reset goes through the gateway: one attempt, no
        // retry, and the host stays deferred for the next batch.
        let store = Store::memory()?;
        let mut refused = exchange(GRAPHQL, 403, None, None, None, Value::Null);
        let reset = (std::time::SystemTime::now() + Duration::from_secs(3600))
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        refused
            .response
            .headers
            .insert("x-ratelimit-remaining", "0".parse().unwrap());
        refused
            .response
            .headers
            .insert("x-ratelimit-reset", reset.to_string().parse().unwrap());
        let github = scripted(20, Some("fixture-token"), [refused])?;
        let batch = github.statuses(&store, &issues, Freshness::Default, time())?;
        assert_eq!(github.requests(), 1);
        assert_eq!(github.client.gateway.metrics().retries, 0);
        for result in [&batch.results[0], &batch.results[BATCH_SIZE]] {
            assert!(!result.verified());
            assert_eq!(result.warnings.len(), 1);
            assert!(
                result.warnings[0]
                    .starts_with("GitHub's rate limit is used up (HTTP 403, retry in ")
                    && result.warnings[0].ends_with("s); the check stopped"),
                "{:?}",
                result.warnings
            );
        }
        Ok(())
    }

    #[test]
    fn a_rejected_token_stops_the_check_after_one_request() -> Result<()> {
        const REJECTED: &str = "GitHub rejected the token (HTTP 401); check GITHUB_TOKEN/GH_TOKEN or run `gh auth login`. The check stopped: it does not fall back to requests without a token";
        let store = Store::memory()?;
        // Three batches' worth of issues, and one scripted answer: a second
        // request, with or without the token, would panic the transport.
        let issues: Vec<_> = (1..=250).map(|number| ("o/r", number)).collect();
        let github = scripted(
            20,
            Some("fixture-token"),
            [exchange(GRAPHQL, 401, None, None, None, Value::Null)],
        )?;
        let batch = github.statuses(&store, &issues, Freshness::Default, time())?;
        assert_eq!(github.requests(), 1);
        assert!(!batch.budget_exhausted);
        for result in &batch.results {
            assert!(!result.verified() && result.status.is_none());
            assert_eq!(result.warnings, [REJECTED]);
            assert!(!format!("{result:?}").contains("fixture-token"));
        }
        // The caller's next batch of the same run is not sent either.
        let next = github.statuses(&store, &[("x/y", 1)], Freshness::Default, time())?;
        assert_eq!(next.results[0].warnings, [REJECTED]);
        assert!(!next.budget_exhausted);
        assert_eq!(github.requests(), 1);
        // Nothing was cached as an answer.
        let pending = github.client.pending(
            &store,
            &[Some(("o/r".to_owned(), 1))],
            Freshness::Default,
            time(),
        )?;
        assert_eq!((pending.fetch, pending.cached), (1, 0));
        Ok(())
    }

    #[test]
    fn an_unreachable_github_stops_the_check_with_and_without_a_token() -> Result<()> {
        let issues: Vec<_> = (1..=250).map(|number| ("o/r", number)).collect();
        let store = Store::memory()?;
        let github = scripted(
            20,
            Some("fixture-token"),
            [graphql(Value::Null).unreachable()],
        )?;
        let batch = github.statuses(&store, &issues, Freshness::Default, time())?;
        assert_eq!(github.requests(), 1);
        assert!(!batch.budget_exhausted);
        let reason =
            "GitHub request failed (POST api.github.com: connection refused); the check stopped";
        assert!(batch
            .results
            .iter()
            .all(|result| !result.verified() && result.warnings == [reason]));

        // Over REST every issue would otherwise cost a failed request. The
        // reason stays the same when that request was the last one allowed.
        for budget in [20, 1] {
            let store = Store::memory()?;
            let github = scripted(
                budget,
                None,
                [exchange(
                    "https://api.github.com/repos/o/r/issues/1",
                    200,
                    None,
                    None,
                    None,
                    Value::Null,
                )
                .unreachable()],
            )?;
            let batch = github.statuses(&store, &issues[..3], Freshness::Default, time())?;
            assert_eq!(github.requests(), 1);
            assert!(!batch.budget_exhausted, "{budget}");
            let reason =
                "GitHub request failed (GET api.github.com: connection refused); the check stopped";
            assert_eq!(
                batch.results[0].warnings,
                [UNAUTHENTICATED, TOKEN_HINT, reason]
            );
            assert_eq!(batch.results[1].warnings, [reason], "{budget}");
            assert_eq!(batch.results[2].warnings, [reason], "{budget}");
            assert!(batch.results.iter().all(|result| !result.verified()));
        }
        Ok(())
    }

    #[test]
    fn a_failed_query_is_reported_without_caching_or_leaking_the_token() -> Result<()> {
        let store = Store::memory()?;
        let github = scripted(
            20,
            Some("fixture-token"),
            [
                graphql(json!({"data": null, "errors": [{"message": "Something went wrong"}]})),
                exchange(GRAPHQL, 401, None, None, None, Value::Null),
            ],
        )?;
        let failed = github.statuses(&store, &[("o/r", 1)], Freshness::Default, time())?;
        assert_eq!(
            failed.results[0].warnings,
            ["GitHub query failed: Something went wrong"]
        );
        let unauthorized = github.statuses(&store, &[("o/r", 1)], Freshness::Default, time())?;
        assert!(unauthorized.results[0].warnings[0]
            .starts_with("GitHub rejected the token (HTTP 401); check GITHUB_TOKEN/GH_TOKEN"));
        assert_eq!(github.requests(), 2);
        for result in failed.results.iter().chain(&unauthorized.results) {
            assert!(!result.verified());
            assert!(!format!("{result:?}").contains("fixture-token"));
        }
        Ok(())
    }

    #[test]
    fn timeline_order_and_closing_references_decide_what_a_pull_request_closes() {
        let event = |kind: &str, field: &str, number: u64, state: &str| json!({"__typename": kind, field: pr(number, state, false)});
        let mention_of = |number: u64| {
            let mut mention = event("CrossReferencedEvent", "source", number, "OPEN");
            mention["willCloseTarget"] = json!(false);
            mention
        };
        let mention = mention_of(3);
        let status = parse_issue(
            "o/r",
            &node(
                "OPEN",
                &[],
                json!([pr(5, "OPEN", false)]),
                json!([
                    // Linked by hand, then unlinked: no longer linked at all.
                    event("ConnectedEvent", "subject", 1, "OPEN"),
                    event("DisconnectedEvent", "subject", 1, "OPEN"),
                    // Unlinked, then linked again.
                    event("DisconnectedEvent", "subject", 2, "MERGED"),
                    event("ConnectedEvent", "subject", 2, "MERGED"),
                    mention.clone(),
                    event("DisconnectedEvent", "subject", 5, "OPEN"),
                    // Mentioned, linked, unlinked: the mention is still
                    // there, though 0.3.1's list dropped the pull request.
                    mention_of(8),
                    event("ConnectedEvent", "subject", 8, "OPEN"),
                    event("DisconnectedEvent", "subject", 8, "OPEN"),
                    // Unlinked, then mentioned again: listed again.
                    event("ConnectedEvent", "subject", 9, "OPEN"),
                    event("DisconnectedEvent", "subject", 9, "OPEN"),
                    mention_of(9),
                ]),
            ),
        )
        .unwrap();
        let facts: Vec<_> = status
            .prs
            .as_ref()
            .unwrap()
            .iter()
            .map(|pr| {
                (
                    pr.label(Some("o/r")),
                    pr.state.as_str(),
                    pr.closes,
                    pr.claims,
                )
            })
            .collect();
        assert_eq!(
            facts,
            [
                ("#2".to_owned(), "merged", Some(true), false),
                ("#3".to_owned(), "open", Some(false), true),
                // GitHub's current closing references win over the timeline.
                ("#5".to_owned(), "open", Some(true), true),
                ("#8".to_owned(), "open", Some(false), true),
                ("#9".to_owned(), "open", Some(false), true),
            ]
        );
        // The 0.3.1 list holds what the timeline says and nothing else:
        // #5 was unlinked there, whatever closes the issue now.
        let listed: Vec<_> = [2, 3, 9]
            .iter()
            .map(|number| format!("https://github.com/o/r/pull/{number}"))
            .collect();
        assert_eq!(status.linked_prs, listed);
        assert_eq!(status.taken_by, Some(TakenBy::ClosingPr));
        assert_eq!(status.claiming_pr().unwrap().label(None), "o/r#5");
        assert!(parse_issue("o/r", &json!({"state": "OPEN"})).is_none());

        // An open pull request that was only ever linked by hand, and is
        // unlinked again, leaves the issue free.
        let unlinked = parse_issue(
            "o/r",
            &node(
                "OPEN",
                &[],
                json!([]),
                json!([
                    event("ConnectedEvent", "subject", 1, "OPEN"),
                    event("DisconnectedEvent", "subject", 1, "OPEN"),
                ]),
            ),
        )
        .unwrap();
        assert_eq!(unlinked, GhIssueStatus::new("o/r", "open", [], []));
        assert_eq!(unlinked.available, Some(true));
        assert!(!unlinked.truncated);
    }

    #[test]
    fn a_partial_graphql_answer_is_not_taken_as_the_whole_truth() -> Result<()> {
        let store = Store::memory()?;
        let with = |field: &str, nodes: Value| {
            let mut node = untouched();
            node[field]["nodes"] = nodes;
            node
        };
        let github = scripted(
            20,
            Some("fixture-token"),
            [
                // GitHub gave up part-way: data is there, with a hole in it,
                // and the error does not say where.
                graphql(json!({
                    "data": {"r0": {"i1": with("timelineItems", json!([null])), "i2": untouched()}},
                    "errors": [{"message": "timeout while\u{1b}[31m resolving"}],
                })),
                // An error at a repository covers every issue asked of it.
                graphql(json!({
                    "data": {
                        "r0": {"i1": untouched(), "i2": untouched()},
                        "r1": {"i1": untouched()},
                    },
                    "errors": [{"path": ["r0"], "message": "partial"}],
                })),
                // Holes without any error are still holes.
                graphql(json!({"data": {"r0": {
                    "i1": with("timelineItems", json!([null])),
                    "i2": with("closedByPullRequestsReferences", json!([null])),
                    "i3": with("assignees", json!([null])),
                    "i4": with("timelineItems", json!([
                        {"__typename": "CrossReferencedEvent", "willCloseTarget": false, "source": null},
                    ])),
                    "i5": untouched(),
                }}})),
            ],
        )?;
        let two = [("o/r", 1), ("o/r", 2)];
        let failed = github.statuses(&store, &two, Freshness::Default, time())?;
        for result in &failed.results {
            assert!(!result.verified() && result.status.is_none());
            assert_eq!(
                result.warnings,
                ["GitHub query failed: timeout while [31m resolving"]
            );
        }
        // Nothing of it was cached, so all of it is asked again.
        let scoped = github.statuses(
            &store,
            &[("o/r", 1), ("o/r", 2), ("x/y", 1)],
            Freshness::Default,
            time(),
        )?;
        assert_eq!(github.posted(1).0.matches(":issue(").count(), 3);
        let verified: Vec<_> = scoped.results.iter().map(GitHubResult::verified).collect();
        assert_eq!(verified, [false, false, true]);
        assert_eq!(
            scoped.results[0].warnings,
            ["GitHub could not check o/r#1: partial"]
        );

        let issues: Vec<_> = (1..=5).map(|number| ("o/r", number)).collect();
        let holes = github.statuses(&store, &issues, Freshness::Default, time())?;
        let (broken, whole) = holes.results.split_at(4);
        for (result, number) in broken.iter().zip(1..) {
            assert!(!result.verified() && result.status.is_none());
            assert_eq!(
                result.warnings,
                [format!(
                    "GitHub returned unexpected content for o/r#{number}"
                )]
            );
        }
        assert!(whole[0].verified());
        assert_eq!(github.requests(), 3);
        let pending = |number| {
            github.client.pending(
                &store,
                &[Some(("o/r".to_owned(), number))],
                Freshness::Default,
                time(),
            )
        };
        assert_eq!(pending(1)?.fetch, 1);
        assert_eq!(pending(5)?.cached, 1);
        Ok(())
    }

    #[test]
    fn an_issue_with_more_activity_than_one_check_reads_is_not_called_available() -> Result<()> {
        let store = Store::memory()?;
        let long = |mut node: Value| {
            node["timelineItems"]["pageInfo"] = json!({"hasPreviousPage": true});
            node
        };
        let mut short = untouched();
        short["timelineItems"]["pageInfo"] = json!({"hasPreviousPage": false});
        let github = scripted(
            20,
            Some("fixture-token"),
            [graphql(json!({"data": {"r0": {
                "nameWithOwner": "o/r",
                "i1": long(untouched()),
                "i2": long(node("OPEN", &["al"], json!([]), json!([]))),
                "i3": short,
            }}}))],
        )?;
        let issues = [("o/r", 1), ("o/r", 2), ("o/r", 3)];
        let warning = "GitHub issue o/r#1 has more linked activity than one check reads (100 events); an older pull request may still mention it";
        // The cached answer carries the same doubt as the fetched one.
        for _ in 0..2 {
            let batch = github.statuses(&store, &issues, Freshness::Default, time())?;
            let [busy, taken, quiet] = &batch.results[..] else {
                panic!("three results expected");
            };
            // What was read shows no claim, but older events were not read.
            assert!(!busy.verified() && busy.partial);
            let unsettled = busy.status.as_ref().unwrap();
            assert!(unsettled.truncated);
            assert_eq!((unsettled.available, unsettled.taken_by), (None, None));
            assert_eq!(
                unsettled.verdict(Some("o/r")).as_deref(),
                Some("unknown: more linked activity than one check reads")
            );
            assert_eq!(serde_json::to_value(unsettled)?["truncated"], true);
            assert_eq!(busy.warnings, [warning]);
            // Nothing older can free an issue that is already taken.
            assert!(taken.verified() && taken.warnings.is_empty());
            assert!(taken.status.as_ref().unwrap().truncated);
            assert!(quiet.verified() && quiet.warnings.is_empty());
            // A complete record does not mention truncation at all.
            let quiet = serde_json::to_value(quiet.status.as_ref().unwrap())?;
            assert!(quiet.get("truncated").is_none());
        }
        assert_eq!(github.requests(), 1);
        Ok(())
    }

    #[test]
    fn a_renamed_repository_still_counts_its_own_pull_requests() -> Result<()> {
        let store = Store::memory()?;
        let mention = |url: &str| {
            json!([{"__typename": "CrossReferencedEvent", "willCloseTarget": false,
                    "source": {"__typename": "PullRequest", "url": url, "state": "OPEN", "isDraft": false}}])
        };
        let github = scripted(
            20,
            Some("fixture-token"),
            [graphql(json!({"data": {"r0": {
                "nameWithOwner": "New/Name",
                "i1": node("OPEN", &[], json!([]), mention("https://github.com/New/Name/pull/4")),
                "i2": node("OPEN", &[], json!([]), mention("https://github.com/else/where/pull/4")),
            }}}))],
        )?;
        // Wave still lists the old name; GitHub answers under the new one.
        for _ in 0..2 {
            let batch = github.statuses(
                &store,
                &[("old/name", 1), ("old/name", 2)],
                Freshness::Default,
                time(),
            )?;
            let own = batch.results[0].status.as_ref().unwrap();
            assert!(batch.results[0].verified());
            assert_eq!(own.taken_by, Some(TakenBy::ReferencingPr));
            assert_eq!(
                own.verdict(Some("old/name")).unwrap(),
                "taken: open PR New/Name#4 mentions this issue"
            );
            let other = batch.results[1].status.as_ref().unwrap();
            assert_eq!(other.available, Some(true));
        }
        assert_eq!(github.requests(), 1);
        assert_eq!(github.posted(0).1, json!({"o0": "old", "n0": "name"}));
        Ok(())
    }

    #[test]
    fn only_open_pull_requests_that_close_or_share_the_repository_take_an_issue() {
        let own = "https://github.com/Owner/Repo/pull/";
        let other = "https://github.com/else/where/pull/9";
        let taken = |state: &str, assignees: &[&str], prs: Vec<GhPr>| {
            let status = GhIssueStatus::new(
                "owner/repo",
                state,
                assignees.iter().map(|login| (*login).to_owned()),
                prs,
            );
            assert_eq!(status.available, Some(status.taken_by.is_none()));
            (status.taken_by, status.verdict(Some("owner/repo")).unwrap())
        };
        let pr =
            |url: String, state: &str, closes: Option<bool>| GhPr::new(url, state, false, closes);
        let available = (None, "available on GitHub".to_owned());
        assert_eq!(taken("OPEN", &[], vec![]), available);
        // Finished or abandoned work, and mentions from elsewhere, leave it open.
        assert_eq!(
            taken(
                "open",
                &[],
                vec![
                    pr(format!("{own}1"), "merged", Some(true)),
                    pr(format!("{own}2"), "closed", Some(true)),
                    pr(format!("{own}3"), "closed", Some(false)),
                    pr(other.into(), "open", Some(false)),
                    pr(other.into(), "open", None),
                ]
            ),
            available
        );
        // What GitHub did not say is not good news: an open pull request
        // elsewhere that may or may not close the issue, or one whose state
        // is unknown, leaves the answer open.
        let unknown = |prs: Vec<GhPr>| {
            let status = GhIssueStatus::new("owner/repo", "open", [], prs);
            assert_eq!((status.available, status.taken_by), (None, None));
            status.verdict(Some("owner/repo")).unwrap()
        };
        assert_eq!(
            unknown(vec![pr(other.into(), "open", None)]),
            "unknown: open PR else/where#9 may close this issue"
        );
        assert_eq!(
            unknown(vec![
                pr(format!("{own}1"), "merged", Some(true)),
                pr(format!("{own}4"), "unknown", None),
            ]),
            "unknown: PR #4 may be open"
        );
        // Unless something known already takes the issue.
        assert_eq!(
            taken("open", &["al"], vec![pr(other.into(), "open", None)]),
            (Some(TakenBy::Assignee), "taken: assigned to al".into())
        );
        assert_eq!(
            taken("open", &[], vec![pr(other.into(), "open", Some(true))]),
            (
                Some(TakenBy::ClosingPr),
                "taken: open PR else/where#9".into()
            )
        );
        assert_eq!(
            taken(
                "open",
                &[],
                vec![pr(format!("{own}7"), "open", Some(false))]
            ),
            (
                Some(TakenBy::ReferencingPr),
                "taken: open PR #7 mentions this issue".into()
            )
        );
        // A closing pull request outranks a mention, an assignee both, and a
        // closed issue everything.
        let both = || {
            vec![
                pr(format!("{own}7"), "open", Some(false)),
                pr(format!("{own}8"), "open", Some(true)),
            ]
        };
        assert_eq!(
            taken("open", &[], both()),
            (Some(TakenBy::ClosingPr), "taken: open PR #8".into())
        );
        assert_eq!(
            taken("open", &["bo", "al"], both()),
            (Some(TakenBy::Assignee), "taken: assigned to al, bo".into())
        );
        assert_eq!(
            taken("CLOSED", &["al"], both()),
            (Some(TakenBy::Closed), "taken: closed on GitHub".into())
        );
        // One pull request seen twice keeps what is known about it.
        let merged = GhIssueStatus::new(
            "owner/repo",
            "open",
            [],
            vec![
                pr(other.into(), "unknown", None),
                pr(other.into(), "open", Some(true)),
                pr(other.into(), "open", Some(false)),
            ],
        );
        assert_eq!(merged.linked_prs, [other]);
        assert_eq!(merged.taken_by, Some(TakenBy::ClosingPr));
    }

    #[test]
    fn records_from_before_pull_request_states_still_load_and_compare() -> Result<()> {
        let url = "https://github.com/o/r/pull/2";
        let old: GhIssueStatus =
            serde_json::from_value(json!({"state": "open", "assignees": [], "linked_prs": [url]}))?;
        assert_eq!((&old.prs, old.available, old.taken_by), (&None, None, None));
        assert_eq!(old.verdict(None), None);
        let pull = |state: &str| vec![GhPr::new(url, state, false, Some(true))];
        let new = GhIssueStatus::new("o/r", "open", [], pull("open"));
        // The same issue, seen with more detail, has not changed.
        assert!(!old.differs_from(&new) && !new.differs_from(&old));
        assert!(new.differs_from(&GhIssueStatus::new("o/r", "open", [], pull("merged"))));
        assert!(old.differs_from(&GhIssueStatus::new("o/r", "closed", [], pull("open"))));
        assert!(old.differs_from(&GhIssueStatus::new(
            "o/r",
            "open",
            ["al".into()],
            pull("open")
        )));
        // The list of pull requests is written as 0.3.1 wrote it, so a
        // pull request that is gone from it is a change.
        assert!(old.differs_from(&GhIssueStatus::new("o/r", "open", [], [])));
        // Without a token a mention's effect is unknown; learning it with a
        // token later is not a change, but a different answer is.
        let seen =
            |closes| GhIssueStatus::new("o/r", "open", [], [GhPr::new(url, "open", false, closes)]);
        for known in [Some(false), Some(true)] {
            assert!(
                !seen(None).differs_from(&seen(known)) && !seen(known).differs_from(&seen(None))
            );
        }
        assert!(seen(Some(false)).differs_from(&seen(Some(true))));
        let draft = GhIssueStatus::new("o/r", "open", [], [GhPr::new(url, "open", true, None)]);
        assert!(seen(None).differs_from(&draft));

        // A 0.3.1 snapshot of a busy issue, and what one check reads of it
        // now: the latest links only, which is not a change.
        let pulls = |numbers: &[u64]| -> Vec<Value> {
            numbers
                .iter()
                .map(|number| pr(*number, "MERGED", false))
                .collect()
        };
        let window = |assignees: &[&str], closing: Value, numbers: &[u64]| {
            let events: Vec<_> = pulls(numbers)
                .into_iter()
                .map(|source| json!({"__typename": "CrossReferencedEvent", "willCloseTarget": false, "source": source}))
                .collect();
            let mut node = node("OPEN", assignees, closing, json!(events));
            node["timelineItems"]["pageInfo"] = json!({"hasPreviousPage": true});
            parse_issue("o/r", &node).unwrap()
        };
        let before: GhIssueStatus = serde_json::from_value(json!({
            "state": "open", "assignees": ["alice"],
            "linked_prs": ["https://github.com/o/r/pull/1", "https://github.com/o/r/pull/2"],
        }))?;
        let first = window(&["alice"], json!([]), &[2]);
        assert!(first.truncated);
        assert_eq!(first.linked_prs, ["https://github.com/o/r/pull/2"]);
        assert!(!before.differs_from(&first) && !first.differs_from(&before));
        // New cross-references slide the window; the issue has not changed.
        let slid = window(&["alice"], json!([]), &[3, 4]);
        assert!(!first.differs_from(&slid) && !slid.differs_from(&first));
        // What did change is still reported: the assignee left, or an open
        // pull request now closes the issue.
        assert!(first.differs_from(&window(&[], json!([]), &[3, 4])));
        assert!(before.differs_from(&window(&[], json!([]), &[2])));
        let closing = window(&["alice"], json!([pr(9, "OPEN", false)]), &[3, 4]);
        assert!(slid.differs_from(&closing) && closing.differs_from(&slid));
        // So is a change of verdict: a complete read found the issue free,
        // and the latest links now hold an open pull request of the same
        // repository that mentions it.
        let mentioned = |closes| {
            let mention = GhPr::new("https://github.com/o/r/pull/5", "open", false, closes);
            GhIssueStatus::new("o/r", "open", [], [mention])
        };
        let busy = |closes| GhIssueStatus {
            truncated: true,
            ..mentioned(closes)
        };
        let free = GhIssueStatus::new("o/r", "open", [], []);
        assert_eq!(busy(Some(false)).taken_by, Some(TakenBy::ReferencingPr));
        assert!(free.differs_from(&busy(Some(false))) && busy(Some(false)).differs_from(&free));
        // Learning with a token that the mention closes is no change here
        // either, while a pull request that stopped closing is one.
        for known in [Some(false), Some(true)] {
            assert!(!mentioned(None).differs_from(&busy(known)), "{known:?}");
            assert!(!busy(known).differs_from(&mentioned(None)), "{known:?}");
        }
        assert!(mentioned(Some(false)).differs_from(&busy(Some(true))));
        assert!(busy(Some(true)).differs_from(&busy(Some(false))));
        // A mention that left the window leaves the verdict unknown, which
        // is no change; one that is still there and was merged is.
        let slid = GhIssueStatus {
            truncated: true,
            available: None,
            ..GhIssueStatus::new("o/r", "open", [], [])
        };
        assert!(!busy(Some(false)).differs_from(&slid));
        // The other way round an open pull request entered the window:
        // new activity, which takes an issue whose verdict was open.
        assert!(slid.differs_from(&busy(Some(false))));
        // Learning that such an issue is free is no change on GitHub.
        assert!(!slid.differs_from(&free) && !free.differs_from(&slid));
        let merged = GhIssueStatus {
            truncated: true,
            available: None,
            ..GhIssueStatus::new(
                "o/r",
                "open",
                [],
                [GhPr::new(
                    "https://github.com/o/r/pull/5",
                    "merged",
                    false,
                    Some(false),
                )],
            )
        };
        assert!(busy(Some(false)).differs_from(&merged) && merged.differs_from(&busy(Some(false))));
        // Two complete records are compared in full.
        let whole = |numbers: &[u64]| {
            let prs = numbers.iter().map(|number| {
                GhPr::new(
                    format!("https://github.com/o/r/pull/{number}"),
                    "merged",
                    false,
                    Some(false),
                )
            });
            GhIssueStatus::new("o/r", "open", ["alice".to_owned()], prs)
        };
        assert!(whole(&[1, 2]).differs_from(&whole(&[2])));
        assert!(!whole(&[1, 2]).differs_from(&whole(&[1, 2])));
        // A snapshot written with the flag reads back with it.
        let stored: GhIssueStatus = serde_json::from_value(serde_json::to_value(&first)?)?;
        assert_eq!(stored, first);

        // A cached status is judged by the current rule when it is read.
        let store = Store::memory()?;
        let mut stored = new.clone();
        stored.available = Some(true);
        stored.taken_by = None;
        cache_status(&store, "O/R", 4, Some(&stored), time())?;
        cache_status(&store, "o/r", 5, None, time())?;
        assert!(cache_status(&store, "bad repo", 5, None, time()).is_err());
        let github = scripted(1, Some("fixture-token"), [])?;
        let batch = github.statuses(
            &store,
            &[("o/r", 4), ("o/r", 5)],
            Freshness::Default,
            time(),
        )?;
        assert_eq!(batch.results[0].status.as_ref(), Some(&new));
        assert_eq!(
            batch.results[1].warnings,
            ["GitHub issue o/r#5 is unavailable"]
        );
        assert_eq!(github.requests(), 0);
        Ok(())
    }

    /// What the REST path makes of o/r#17, given its issue record and its
    /// one page of timeline events.
    fn rest_result(issue: Value, timeline: Value) -> Result<GitHubResult> {
        let store = Store::memory()?;
        let github = scripted(
            20,
            None,
            [
                exchange(ISSUE, 200, None, None, None, issue),
                exchange(TIMELINE, 200, None, None, None, timeline),
            ],
        )?;
        let batch = github.statuses(&store, &[("o/r", 17)], Freshness::Default, time())?;
        Ok(batch.results.into_iter().next().unwrap())
    }

    /// A REST timeline event about pull request `url`.
    fn rest_event(kind: &str, url: &str, state: &str) -> Value {
        let pull = json!({"state": state, "pull_request": {"html_url": url, "merged_at": null}});
        if kind == "cross-referenced" {
            json!({"event": kind, "source": {"issue": pull}})
        } else {
            json!({"event": kind, "subject": pull})
        }
    }

    /// `linked_prs` as 0.3.1 computed it from a REST timeline.
    fn list_of_0_3_1(events: &Value) -> Vec<String> {
        let mut prs = BTreeSet::new();
        for event in events.as_array().unwrap() {
            let source = &event["source"]["issue"];
            let target = &event["subject"];
            let url = [source, target].into_iter().find_map(|issue| {
                let pr = issue.get("pull_request")?.as_object()?;
                pr.get("html_url")
                    .and_then(Value::as_str)
                    .or_else(|| issue["html_url"].as_str())
            });
            let Some(url) = url else { continue };
            match event["event"].as_str() {
                Some("cross-referenced" | "connected") => {
                    prs.insert(url.to_owned());
                }
                Some("disconnected") => {
                    prs.remove(url);
                }
                _ => {}
            }
        }
        prs.into_iter().collect()
    }

    /// The GraphQL timeline node of a REST fixture event.
    fn graphql_event(event: &Value) -> Value {
        let pull = [&event["source"]["issue"], &event["subject"]]
            .into_iter()
            .find(|pull| pull.is_object())
            .unwrap();
        let pull = json!({
            "__typename": "PullRequest",
            "url": pull["pull_request"]["html_url"],
            "state": pull["state"].as_str().unwrap().to_uppercase(),
            "isDraft": false,
        });
        match event["event"].as_str().unwrap() {
            "cross-referenced" => json!({
                "__typename": "CrossReferencedEvent", "willCloseTarget": false, "source": pull,
            }),
            "connected" => json!({"__typename": "ConnectedEvent", "subject": pull}),
            _ => json!({"__typename": "DisconnectedEvent", "subject": pull}),
        }
    }

    #[test]
    fn a_mention_outlives_a_manual_link_that_is_added_and_removed() -> Result<()> {
        let own = "https://github.com/o/r/pull/8";
        let outside = "https://github.com/else/where/pull/7";
        let open = json!({"state": "open", "assignees": []});
        let linked_and_unlinked = |url: &str| {
            json!([
                rest_event("cross-referenced", url, "open"),
                rest_event("connected", url, "open"),
                rest_event("disconnected", url, "open"),
            ])
        };

        // An open pull request of the repository mentions the issue. Linking
        // it by hand and unlinking it again leaves the mention, so it still
        // takes the issue, on both paths.
        let events = linked_and_unlinked(own);
        let rest = rest_result(open.clone(), events.clone())?;
        let nodes: Vec<_> = events
            .as_array()
            .unwrap()
            .iter()
            .map(graphql_event)
            .collect();
        let graphql = parse_issue("o/r", &node("OPEN", &[], json!([]), json!(nodes))).unwrap();
        assert!(rest.verified(), "{:?}", rest.warnings);
        for (status, closes) in [
            (rest.status.as_ref().unwrap(), None),
            (&graphql, Some(false)),
        ] {
            assert_eq!(status.taken_by, Some(TakenBy::ReferencingPr), "{closes:?}");
            assert_eq!(status.available, Some(false));
            let prs = status.prs.as_ref().unwrap();
            assert_eq!(prs.len(), 1);
            assert_eq!(
                (
                    prs[0].url.as_str(),
                    prs[0].state.as_str(),
                    prs[0].closes,
                    prs[0].claims
                ),
                (own, "open", closes, true)
            );
            // The legacy list is what 0.3.1 wrote for this timeline.
            assert_eq!(status.linked_prs, list_of_0_3_1(&events));
            assert!(status.linked_prs.is_empty());
        }

        // Outside the repository the mention may still close the issue,
        // which REST does not tell: unknown, not available.
        let rest = rest_result(open.clone(), linked_and_unlinked(outside))?;
        assert!(!rest.verified());
        let status = rest.status.as_ref().unwrap();
        assert_eq!((status.available, status.taken_by), (None, None));
        assert_eq!(status.prs.as_ref().unwrap()[0].closes, None);

        // While it is linked, it closes the issue.
        let linked = json!([
            rest_event("cross-referenced", outside, "open"),
            rest_event("connected", outside, "open"),
        ]);
        let rest = rest_result(open.clone(), linked.clone())?;
        let status = rest.status.as_ref().unwrap();
        assert_eq!(status.taken_by, Some(TakenBy::ClosingPr));
        assert_eq!(status.linked_prs, list_of_0_3_1(&linked));

        // A pull request that was only ever linked by hand is gone once it
        // is unlinked.
        let only_linked = json!([
            rest_event("connected", own, "open"),
            rest_event("disconnected", own, "open"),
        ]);
        let rest = rest_result(open, only_linked)?;
        assert!(rest.verified());
        // REST reads every comment, and found no application among them.
        let free = GhIssueStatus {
            applications: Some(Box::new(GhApplications::default())),
            ..GhIssueStatus::new("o/r", "open", [], [])
        };
        assert_eq!(rest.status, Some(free));
        Ok(())
    }

    #[test]
    fn an_upgrade_reads_the_same_timeline_as_unchanged() -> Result<()> {
        let pull = |number: u64| format!("https://github.com/o/r/pull/{number}");
        let outside = "https://github.com/else/where/pull/7";
        // Mentions, links and unlinks in every order 0.3.1 told apart.
        let events = json!([
            rest_event("cross-referenced", &pull(1), "merged"),
            rest_event("connected", &pull(2), "closed"),
            rest_event("cross-referenced", &pull(3), "closed"),
            rest_event("connected", &pull(3), "closed"),
            rest_event("disconnected", &pull(3), "closed"),
            rest_event("connected", &pull(4), "closed"),
            rest_event("disconnected", &pull(4), "closed"),
            rest_event("disconnected", &pull(5), "closed"),
            rest_event("cross-referenced", &pull(5), "closed"),
            rest_event("cross-referenced", outside, "closed"),
        ]);
        let legacy = list_of_0_3_1(&events);
        assert_eq!(legacy, [outside.to_owned(), pull(1), pull(2), pull(5)]);
        let old: GhIssueStatus = serde_json::from_value(
            json!({"state": "open", "assignees": ["al"], "linked_prs": legacy}),
        )?;

        let issue = json!({"state": "open", "assignees": [{"login": "al"}]});
        let rest = rest_result(issue, events.clone())?.status.unwrap();
        let nodes: Vec<_> = events
            .as_array()
            .unwrap()
            .iter()
            .map(graphql_event)
            .collect();
        let graphql = parse_issue("o/r", &node("OPEN", &["al"], json!([]), json!(nodes))).unwrap();
        for new in [&rest, &graphql] {
            assert_eq!(new.linked_prs, old.linked_prs);
            assert!(!old.differs_from(new) && !new.differs_from(&old));
            // The pull request that still mentions the issue is not lost.
            let urls: Vec<_> = new.prs.iter().flatten().map(|pr| pr.url.as_str()).collect();
            assert_eq!(
                urls,
                [outside.to_owned(), pull(1), pull(2), pull(3), pull(5)]
            );
        }
        assert!(!rest.differs_from(&graphql) && !graphql.differs_from(&rest));
        // GitHub's own list of closing pull requests is no timeline event
        // and 0.3.1 never read it, so it adds nothing to that list.
        let closing = json!([pr(4, "CLOSED", false)]);
        let with_closing =
            parse_issue("o/r", &node("OPEN", &["al"], closing, json!(nodes))).unwrap();
        assert_eq!(with_closing.linked_prs, old.linked_prs);
        assert!(!old.differs_from(&with_closing) && !with_closing.differs_from(&old));
        assert!(with_closing
            .prs
            .iter()
            .flatten()
            .any(|pr| pr.url == pull(4)));

        // Two snapshots 0.3.1 wrote still differ by their lists, as its
        // history reported them, and so does one against a new record.
        let listed = |urls: &[String]| -> Result<GhIssueStatus> {
            Ok(serde_json::from_value(
                json!({"state": "open", "assignees": ["al"], "linked_prs": urls}),
            )?)
        };
        let before = listed(&[pull(1)])?;
        let after = listed(&[pull(1), pull(2)])?;
        assert!(before.differs_from(&after) && after.differs_from(&before));
        assert!(!before.differs_from(&listed(&[pull(1)])?));
        assert!(before.differs_from(&rest) && rest.differs_from(&before));
        Ok(())
    }

    #[test]
    fn pull_request_urls_are_read_by_path_segment() {
        let pr = |url: &str| GhPr::new(url, "open", false, Some(false));
        for (url, reference) in [
            (
                "https://github.com/acme/widgets/pull/7",
                ("acme/widgets", 7),
            ),
            // Repositories named like a part of the path.
            ("https://github.com/acme/pull/pull/7", ("acme/pull", 7)),
            ("https://github.com/pull/pull/pull/7", ("pull/pull", 7)),
            ("https://github.com/acme/issues/pull/7", ("acme/issues", 7)),
            (
                "https://github.com/acme/widgets/pull/7/files",
                ("acme/widgets", 7),
            ),
            (
                "https://github.com/acme/widgets/pull/7#issuecomment-1",
                ("acme/widgets", 7),
            ),
            (
                "https://github.com/acme/widgets/pull/7?diff=split",
                ("acme/widgets", 7),
            ),
        ] {
            assert_eq!(pr(url).reference(), Some(reference), "{url}");
        }
        for url in [
            "https://github.com/acme/pull/7",
            "https://github.com/acme/widgets/issues/7",
            "https://github.com/acme/widgets/pull/x",
            "https://github.com/acme/widgets/pull/",
            "https://github.com/acme/widgets/pull",
            "https://github.com//widgets/pull/7",
            "https://github.com/acme//pull/7",
            "https://github.com/a/b/c/pull/7",
            "https://example.com/acme/widgets/pull/7",
            "https://github.com/acme/widgets/pull/7x",
        ] {
            assert_eq!(pr(url).reference(), None, "{url}");
        }

        // An open pull request of a repository named `pull` takes its issue.
        let url = "https://github.com/acme/pull/pull/7";
        let status = GhIssueStatus::new("Acme/Pull", "open", [], [pr(url)]);
        assert_eq!(status.taken_by, Some(TakenBy::ReferencingPr));
        assert_eq!(status.available, Some(false));
        assert_eq!(
            status.verdict(Some("acme/pull")).as_deref(),
            Some("taken: open PR #7 mentions this issue")
        );
        assert_eq!(pr(url).label(Some("acme/other")), "acme/pull#7");
        assert_eq!(pr(url).label(None), "acme/pull#7");

        // Issue references take the last `/issues/` of the path.
        use crate::engine::IssueReference;
        for (reference, repo) in [
            ("https://github.com/acme/issues/issues/5", "acme/issues"),
            ("https://github.com/issues/issues/issues/5", "issues/issues"),
            ("https://github.com/acme/pull/issues/5", "acme/pull"),
            ("acme/issues#5", "acme/issues"),
        ] {
            assert_eq!(
                IssueReference::parse(reference).unwrap(),
                IssueReference::GitHub(repo.into(), 5),
                "{reference}"
            );
        }
        for reference in [
            "https://github.com/acme/issues/5",
            "https://github.com/acme/pull/pull/5",
            "https://github.com/a/b/c/issues/5",
        ] {
            assert!(IssueReference::parse(reference).is_err(), "{reference}");
        }
    }

    #[test]
    fn rest_fallback_does_not_take_a_pull_request_for_an_issue() -> Result<()> {
        // GitHub's issue endpoint answers for pull requests too. A stale
        // reference to one is not an issue anybody can pick up.
        let store = Store::memory()?;
        let pull = json!({
            "state": "open", "assignees": [],
            "pull_request": {"html_url": "https://github.com/o/r/pull/17", "merged_at": null},
        });
        let github = scripted(20, None, [exchange(ISSUE, 200, None, None, None, pull)])?;
        for requests in [1, 1] {
            let batch = github.statuses(&store, &[("o/r", 17)], Freshness::Default, time())?;
            let result = &batch.results[0];
            assert_eq!(github.requests(), requests);
            assert!(!result.verified() && result.partial);
            assert_eq!(result.status, None);
            assert_eq!(
                result.warnings.last().map(String::as_str),
                Some("GitHub issue o/r#17 is unavailable")
            );
        }

        // The GraphQL path says the same of a number that is a pull request.
        let store = Store::memory()?;
        let github = client([graphql(json!({
            "data": {"r0": {"nameWithOwner": "o/r", "i17": null}},
            "errors": [{
                "type": "NOT_FOUND", "path": ["r0", "i17"],
                "message": "Could not resolve to an Issue with the number of 17.",
            }],
        }))])?;
        let result = github.enrich(&store, "o/r", 17, Freshness::Default, time())?;
        assert!(!result.verified());
        assert_eq!(result.status, None);
        assert_eq!(result.warnings, ["GitHub issue o/r#17 is unavailable"]);
        Ok(())
    }

    #[test]
    fn a_graphql_answer_missing_a_queried_field_is_not_verified() {
        let mention = json!({
            "__typename": "CrossReferencedEvent", "willCloseTarget": false,
            "source": {
                "__typename": "PullRequest", "url": "https://github.com/else/where/pull/7",
                "state": "OPEN", "isDraft": false,
            },
        });
        let complete = node("OPEN", &[], json!([]), json!([mention]));
        assert_eq!(parse_issue("o/r", &complete).unwrap().available, Some(true));
        assert_eq!(
            parse_issue("o/r", &untouched()).unwrap().available,
            Some(true)
        );

        let without = |pointer: &str, field: &str| {
            let mut node = complete.clone();
            let removed = node
                .pointer_mut(pointer)
                .and_then(Value::as_object_mut)
                .and_then(|fields| fields.remove(field));
            assert!(removed.is_some(), "{pointer} {field}");
            node
        };
        for (pointer, field) in [
            // Whether older events exist.
            ("/timelineItems", "pageInfo"),
            ("/timelineItems/pageInfo", "hasPreviousPage"),
            // Whether the outside pull request closes the issue.
            ("/timelineItems/nodes/0", "willCloseTarget"),
            // What kind of event or source this is.
            ("/timelineItems/nodes/0", "__typename"),
            ("/timelineItems/nodes/0/source", "__typename"),
            ("/timelineItems/nodes/0", "source"),
            ("/timelineItems/nodes/0/source", "url"),
            ("", "assignees"),
            ("", "closedByPullRequestsReferences"),
            ("", "state"),
        ] {
            assert_eq!(
                parse_issue("o/r", &without(pointer, field)),
                None,
                "{pointer} {field}"
            );
        }
        // A pull request whose state is missing may be open: unknown.
        let stateless = parse_issue("o/r", &without("/timelineItems/nodes/0/source", "state"));
        assert_eq!(stateless.unwrap().available, None);
        // A null where a boolean was asked for is no answer either.
        let mut nulled = complete.clone();
        nulled["timelineItems"]["pageInfo"]["hasPreviousPage"] = Value::Null;
        assert_eq!(parse_issue("o/r", &nulled), None);
        let mut nulled = complete;
        nulled["timelineItems"]["nodes"][0]["willCloseTarget"] = Value::Null;
        assert_eq!(parse_issue("o/r", &nulled), None);
    }

    #[test]
    fn a_stopped_check_still_answers_from_fresh_cache_entries() -> Result<()> {
        let issues: Vec<_> = (1..=250).map(|number| ("o/r", number)).collect();
        let free = GhIssueStatus::new("o/r", "open", [], []);
        let cached = |store: &Store| -> Result<()> {
            for number in [7, 120, 250] {
                cache_status(store, "o/r", number, Some(&free), time())?;
            }
            Ok(())
        };
        let verified = |batch: &StatusBatch| -> Vec<usize> {
            let verified = batch.results.iter().enumerate();
            verified
                .filter(|(_, result)| result.verified())
                .map(|(index, _)| index + 1)
                .collect()
        };

        // The budget is spent: every cached answer still counts, wherever
        // it sits, and whether or not a fresh one was asked for.
        for (token, freshness) in [
            (Some("fixture-token"), Freshness::Default),
            (Some("fixture-token"), Freshness::Fresh),
            (None, Freshness::Default),
            (None, Freshness::Fresh),
        ] {
            let store = Store::memory()?;
            cached(&store)?;
            let github = scripted(0, token, [])?;
            let batch = github.statuses(&store, &issues, freshness, time())?;
            assert_eq!(github.requests(), 0);
            assert!(batch.budget_exhausted);
            assert_eq!(verified(&batch), [7, 120, 250], "{token:?} {freshness:?}");
            assert_eq!(batch.results[119].status.as_ref(), Some(&free));
            assert_eq!(batch.results[119].as_of, Some(time()));
            assert_eq!(batch.results[0].warnings.last().unwrap(), BUDGET_WARNING);
        }

        // GitHub rejects the token: the same holds, in this call and in
        // the ones after it.
        let store = Store::memory()?;
        cached(&store)?;
        let rejected = exchange(GRAPHQL, 401, None, None, None, json!({}));
        let github = scripted(20, Some("fixture-token"), [rejected])?;
        let batch = github.statuses(&store, &issues[..100], Freshness::Fresh, time())?;
        assert_eq!(verified(&batch), [7]);
        assert!(batch.results[0].warnings[0].starts_with("GitHub rejected the token (HTTP 401)"));
        let batch = github.statuses(&store, &issues[100..], Freshness::Fresh, time())?;
        assert_eq!(verified(&batch), [20, 150]);
        assert_eq!(github.requests(), 1);

        // A fresh read that succeeds with the last request of the budget is
        // not a stopped check: what it found replaces the cached answer,
        // even when that is less than the cache claimed to know.
        let store = Store::memory()?;
        cache_status(&store, "o/r", 17, Some(&free), time())?;
        let github = rest_mention("else/where", false)?;
        let later = time() + TimeDelta::minutes(1);
        let batch = github.statuses(&store, &[("o/r", 17)], Freshness::Fresh, later)?;
        let result = &batch.results[0];
        assert_eq!(github.requests(), 2);
        assert!(!result.verified() && result.unsettled && !batch.budget_exhausted);
        assert_eq!(result.status.as_ref().unwrap().available, None);
        assert_eq!(result.status.as_ref().unwrap().linked_prs.len(), 1);
        assert_eq!(result.as_of, Some(later));
        assert!(result
            .warnings
            .last()
            .unwrap()
            .starts_with("GitHub does not say without a token"));
        // It replaces the cached answer for the runs that follow too: none
        // of them serves the older "available" again.
        let unknown = |result: &GitHubResult| {
            !result.verified()
                && result.unsettled
                && result.status.as_ref().unwrap().available.is_none()
                && result.as_of == Some(later)
        };
        for freshness in [Freshness::Default, Freshness::Offline] {
            let batch = github.statuses(&store, &[("o/r", 17)], freshness, later)?;
            assert!(unknown(&batch.results[0]), "{freshness:?}");
        }
        assert_eq!(github.requests(), 2);
        // Nor does a later check that is stopped before it reads anything.
        let stopped = scripted(0, None, [])?;
        let batch = stopped.statuses(&store, &[("o/r", 17)], Freshness::Fresh, later)?;
        let result = &batch.results[0];
        assert!(!result.verified() && batch.budget_exhausted);
        assert_eq!(result.status.as_ref().unwrap().available, None);

        // The same with a token: an answer that leaves the verdict open
        // (here an issue with more link events than were read) replaces
        // the older one.
        let store = Store::memory()?;
        cache_status(&store, "o/r", 17, Some(&free), time())?;
        let mut busy = untouched();
        busy["timelineItems"]["pageInfo"]["hasPreviousPage"] = json!(true);
        let answer = graphql(json!({"data": {"r0": {"nameWithOwner": "o/r", "i17": busy}}}));
        let github = scripted(20, Some("fixture-token"), [answer])?;
        for freshness in [Freshness::Fresh, Freshness::Default, Freshness::Offline] {
            let batch = github.statuses(&store, &[("o/r", 17)], freshness, later)?;
            assert!(unknown(&batch.results[0]), "{freshness:?}");
        }
        assert_eq!(github.requests(), 1);
        Ok(())
    }

    #[test]
    fn a_late_available_write_cannot_undo_a_newer_unknown() -> Result<()> {
        let store = Store::memory()?;
        let later = time() + TimeDelta::minutes(1);
        rest_mention("else/where", false)?.statuses(
            &store,
            &[("o/r", 17)],
            Freshness::Fresh,
            later,
        )?;
        // A GraphQL request started earlier, but writes its answer last.
        let free = GhIssueStatus::new("o/r", "open", [], []);
        cache_status(&store, "o/r", 17, Some(&free), time())?;
        let offline = scripted(0, None, [])?;
        let batch = offline.statuses(&store, &[("o/r", 17)], Freshness::Offline, later)?;
        assert!(batch.results[0].unsettled);
        assert_eq!(batch.results[0].as_of, Some(later));
        // A later check with a token can still settle it.
        let answer = graphql(json!({"data": {"r0": {"i17": untouched()}}}));
        let retry = scripted(1, Some("fixture-token"), [answer])?;
        let batch = retry.statuses(&store, &[("o/r", 17)], Freshness::Default, later)?;
        assert_eq!(retry.requests(), 1);
        assert!(batch.results[0].verified());
        Ok(())
    }

    #[test]
    fn a_late_unknown_cannot_erase_a_newer_closed_status() -> Result<()> {
        let store = Store::memory()?;
        let later = time() + TimeDelta::minutes(1);
        let closed = GhIssueStatus::new("o/r", "closed", [], []);
        cache_status(&store, "o/r", 17, Some(&closed), later)?;
        rest_mention("else/where", false)?.statuses(
            &store,
            &[("o/r", 17)],
            Freshness::Fresh,
            time(),
        )?;
        let offline = scripted(0, None, [])?;
        let batch = offline.statuses(&store, &[("o/r", 17)], Freshness::Offline, later)?;
        assert_eq!(batch.results[0].status.as_ref(), Some(&closed));
        assert_eq!(batch.results[0].as_of, Some(later));
        Ok(())
    }

    #[test]
    fn an_incomplete_timeline_cannot_restore_available_over_a_new_mention() -> Result<()> {
        let store = Store::memory()?;
        let later = time() + TimeDelta::minutes(1);
        let free = GhIssueStatus::new("o/r", "open", [], []);
        cache_status(&store, "o/r", 17, Some(&free), time())?;
        // Page one already names an open PR in this repository. Page two
        // needs a third request, which the check cannot make.
        let batch =
            rest_mention("o/r", true)?.statuses(&store, &[("o/r", 17)], Freshness::Fresh, later)?;
        assert!(batch.budget_exhausted);
        assert!(!batch.results[0].verified());
        let offline = scripted(0, None, [])?;
        let batch = offline.statuses(&store, &[("o/r", 17)], Freshness::Offline, later)?;
        assert!(!batch.results[0].verified());
        Ok(())
    }

    fn rest_mention(repo: &str, more: bool) -> Result<Scripted> {
        let mention = rest_event(
            "cross-referenced",
            &format!("https://github.com/{repo}/pull/7"),
            "open",
        );
        let link = more.then(|| format!("<{PAGE_TWO}>; rel=\"next\""));
        scripted(
            2,
            None,
            [
                exchange(
                    ISSUE,
                    200,
                    None,
                    None,
                    None,
                    json!({"state": "open", "assignees": []}),
                ),
                exchange(TIMELINE, 200, None, None, link, json!([mention])),
            ],
        )
    }

    #[test]
    fn a_retry_after_reassignment_cannot_reuse_the_old_timeline() -> Result<()> {
        retry_an_incomplete_rest_refresh(false)
    }

    #[test]
    fn a_retry_after_a_timeline_prefix_cannot_reuse_the_old_last_page() -> Result<()> {
        retry_an_incomplete_rest_refresh(true)
    }

    fn retry_an_incomplete_rest_refresh(paged: bool) -> Result<()> {
        let store = Store::memory()?;
        let issues = [("o/r", 17)];
        let open = |assigned| {
            let assignees = if assigned {
                json!([{"login":"al"}])
            } else {
                json!([])
            };
            exchange(
                ISSUE,
                200,
                None,
                None,
                None,
                json!({"state":"open", "assignees":assignees}),
            )
        };
        let prefix = |events| {
            exchange(
                TIMELINE,
                200,
                None,
                None,
                Some(format!("<{PAGE_TWO}>; rel=\"next\"")),
                events,
            )
        };
        let last = if paged { PAGE_TWO } else { TIMELINE };
        let etag = "\"last\"";
        let mut original = vec![open(!paged)];
        let mut refresh = vec![open(false)];
        if paged {
            original.push(prefix(json!([])));
            let closed = rest_event(
                "cross-referenced",
                "https://github.com/o/r/pull/9",
                "closed",
            );
            refresh.push(prefix(json!([closed])));
        }
        original.push(exchange(last, 200, None, Some(etag), None, json!([])));
        let first = scripted(3, None, original)?;
        let batch = first.statuses(&store, &issues, Freshness::Default, time())?;
        assert!(batch.results[0].verified());
        assert_eq!(
            batch.results[0].status.as_ref().unwrap().available,
            Some(paged)
        );

        // The fresh issue or first timeline page supersedes the old verdict.
        // The last page is still inside its TTL but was not refreshed.
        let later = time() + TimeDelta::minutes(1);
        let stopped = scripted(refresh.len() as u32, None, refresh)?;
        let batch = stopped.statuses(&store, &issues, Freshness::Fresh, later)?;
        assert!(batch.budget_exhausted && !batch.results[0].verified());
        let retry = later + TimeDelta::minutes(1);
        for freshness in [Freshness::Offline, Freshness::Default] {
            let blocked = scripted(0, None, [])?;
            let batch = blocked.statuses(&store, &issues, freshness, retry)?;
            let result = &batch.results[0];
            assert!(
                result.partial && !result.verified() && !result.missing,
                "{freshness:?}: {result:?}"
            );
            assert!(result
                .status
                .as_ref()
                .is_none_or(|status| status.available.is_none()));
        }

        // A single request can finish the check. Retain the refreshed
        // prefix and revalidate the older page using its original ETag.
        let resumed = scripted(
            1,
            None,
            [exchange(last, 304, Some(etag), None, None, Value::Null)],
        )?;
        let now = retry + TimeDelta::minutes(1);
        for freshness in [Freshness::Default, Freshness::Offline] {
            let batch = resumed.statuses(&store, &issues, freshness, now)?;
            assert!(batch.results[0].verified());
            let status = batch.results[0].status.as_ref().unwrap();
            assert_eq!(status.available, Some(true));
            assert_eq!(status.linked_prs.len(), usize::from(paged));
        }
        assert_eq!(resumed.requests(), 1);
        Ok(())
    }

    #[test]
    fn what_a_run_reads_of_an_issue_wins_over_its_cache() -> Result<()> {
        let later = time() + TimeDelta::minutes(1);
        let free = GhIssueStatus::new("o/r", "open", [], []);
        let assigned = GhIssueStatus::new("o/r", "open", ["al".to_owned()], []);
        // A fresh check with one request left: it reads the issue, and the
        // budget is spent before its timeline.
        let read = |store: &Store, issue: Value| -> Result<(StatusBatch, Scripted)> {
            let github = scripted(1, None, [exchange(ISSUE, 200, None, None, None, issue)])?;
            let batch = github.statuses(store, &[("o/r", 17)], Freshness::Fresh, later)?;
            assert_eq!(github.requests(), 1);
            Ok((batch, github))
        };
        // What the runs after it are told, without any request.
        let afterwards = |store: &Store| -> Result<Vec<GitHubResult>> {
            let mut results = Vec::new();
            for freshness in [Freshness::Default, Freshness::Offline, Freshness::Fresh] {
                let github = scripted(0, None, [])?;
                let batch = github.statuses(store, &[("o/r", 17)], freshness, later)?;
                results.extend(batch.results);
            }
            Ok(results)
        };

        // The cache says "available", the issue says it is closed, or
        // assigned: taken for certain, whatever its pull requests are.
        for (issue, reason) in [
            (json!({"state": "closed", "assignees": []}), TakenBy::Closed),
            (
                json!({"state": "open", "assignees": [{"login": "al"}]}),
                TakenBy::Assignee,
            ),
        ] {
            let store = Store::memory()?;
            cache_status(&store, "o/r", 17, Some(&free), time())?;
            let (batch, _) = read(&store, issue)?;
            let taken = |result: &GitHubResult| {
                let status = result.status.as_ref().unwrap();
                result.verified()
                    && !result.missing
                    && status.available == Some(false)
                    && status.taken_by == Some(reason)
                    // Its pull requests were not read.
                    && status.truncated
                    && status.prs.is_none()
                    && status.linked_prs.is_empty()
                    && result.as_of == Some(later)
            };
            assert!(taken(&batch.results[0]), "{reason:?}");
            assert!(batch.results[0]
                .warnings
                .contains(&BUDGET_WARNING.to_owned()));
            assert!(afterwards(&store)?.iter().all(taken), "{reason:?}");
            // A record of what was linked before is not compared with it:
            // only the state and the assignees are news.
            let pull = GhPr::new("https://github.com/o/r/pull/9", "merged", false, Some(true));
            let before = GhIssueStatus::new("o/r", "closed", [], [pull]);
            let unread = batch.results[0].status.as_ref().unwrap();
            let changed = reason == TakenBy::Assignee;
            assert_eq!(before.differs_from(unread), changed);
            assert_eq!(unread.differs_from(&before), changed);
        }

        // The cache says there is no such issue, or that it is assigned,
        // and the issue is there, open and unassigned: neither cached
        // verdict stands, and nothing else is known yet.
        for cached in [None, Some(&assigned)] {
            let store = Store::memory()?;
            cache_status(&store, "o/r", 17, cached, time())?;
            let (batch, _) = read(&store, json!({"state": "open", "assignees": []}))?;
            let pending = |result: &GitHubResult| {
                !result.verified()
                    && !result.missing
                    && !result.unsettled
                    && result.status.as_ref().is_none_or(|status| {
                        status.available.is_none() && status.taken_by.is_none()
                    })
            };
            assert!(pending(&batch.results[0]), "{cached:?}");
            assert!(batch.budget_exhausted);
            assert!(afterwards(&store)?.iter().all(pending), "{cached:?}");
        }

        // A cached verdict that fits what was read still answers for the
        // part that was not, and says why it had to.
        let store = Store::memory()?;
        cache_status(&store, "o/r", 17, Some(&free), time())?;
        let (batch, _) = read(&store, json!({"state": "open", "assignees": []}))?;
        let result = &batch.results[0];
        assert!(result.verified() && batch.budget_exhausted);
        assert_eq!(result.status.as_ref(), Some(&free));
        assert_eq!(result.as_of, Some(time()));
        assert!(result.warnings.contains(&BUDGET_WARNING.to_owned()));
        Ok(())
    }

    #[test]
    fn a_stop_is_reported_even_when_the_cache_answers_every_issue() -> Result<()> {
        let free = GhIssueStatus::new("o/r", "open", [], []);
        let later = time() + TimeDelta::minutes(1);
        let limited = || {
            graphql(json!({
                "data": null,
                "errors": [{"type": "RATE_LIMITED", "message": "API rate limit exceeded"}],
            }))
        };
        for (token, stop, reason) in [
            (
                Some("fixture-token"),
                Some(exchange(GRAPHQL, 401, None, None, None, json!({}))),
                "GitHub rejected the token (HTTP 401)",
            ),
            (
                Some("fixture-token"),
                Some(limited()),
                "GitHub's rate limit is used up",
            ),
            (
                None,
                Some(exchange(ISSUE, 403, None, None, None, json!({}))),
                "GitHub refused the request (HTTP 403)",
            ),
            (Some("fixture-token"), None, BUDGET_WARNING),
            (None, None, BUDGET_WARNING),
        ] {
            let store = Store::memory()?;
            cache_status(&store, "o/r", 17, Some(&free), time())?;
            // Every issue of the check is cached, and a fresh answer was
            // asked for.
            let github = match stop {
                Some(stop) => scripted(20, token, [stop])?,
                None => scripted(0, token, [])?,
            };
            let batch = github.statuses(&store, &[("o/r", 17)], Freshness::Fresh, later)?;
            let result = &batch.results[0];
            // The cached status answers, dated as it is.
            assert!(result.verified(), "{reason}");
            assert_eq!(result.status.as_ref(), Some(&free));
            assert_eq!(result.as_of, Some(time()));
            // And the check says that it stopped, and why.
            let reasons: Vec<_> = result
                .warnings
                .iter()
                .filter(|warning| warning.starts_with(reason))
                .collect();
            assert_eq!(reasons.len(), 1, "{reason}: {:?}", result.warnings);
            assert!(result.warnings.contains(&CACHED_AFTER_STOP.to_owned()));
        }
        // A cached status that no refresh was asked for needs no excuse.
        let store = Store::memory()?;
        cache_status(&store, "o/r", 17, Some(&free), time())?;
        let github = scripted(0, None, [])?;
        let batch = github.statuses(&store, &[("o/r", 17)], Freshness::Default, later)?;
        assert!(batch.results[0].verified() && batch.results[0].warnings.is_empty());
        Ok(())
    }

    #[test]
    fn a_definitive_no_is_told_apart_from_a_check_that_failed() -> Result<()> {
        const GONE: &str = "GitHub issue o/r#17 is unavailable";
        let not_found = |path: Value| json!({"type": "NOT_FOUND", "path": path, "message": "Could not resolve"});

        // GraphQL: `NOT_FOUND` at the issue's alias, or at its repository's,
        // is GitHub saying that there is no such issue. Any other error, and
        // a null without one, is a check that failed.
        let store = Store::memory()?;
        let github = scripted(
            20,
            Some("fixture-token"),
            [graphql(json!({
                "data": {
                    "r0": {
                        "nameWithOwner": "o/r", "i17": null, "i18": null, "i19": null,
                        "i20": untouched(), "i21": null,
                    },
                    "r1": null,
                },
                "errors": [
                    not_found(json!(["r0", "i17"])),
                    {"type": "FORBIDDEN", "path": ["r0", "i18"], "message": "Resource not accessible"},
                    // Below the issue, it is a part of the answer that
                    // was not found, whatever that did to the rest.
                    not_found(json!(["r0", "i21", "timelineItems", "nodes", 0, "source"])),
                    not_found(json!(["r1"])),
                ],
            }))],
        )?;
        let issues = [
            ("o/r", 17),
            ("o/r", 18),
            ("o/r", 19),
            ("o/r", 20),
            ("o/r", 21),
            ("gone/repo", 1),
        ];
        let batch = github.statuses(&store, &issues, Freshness::Default, time())?;
        let missing: Vec<_> = batch.results.iter().map(|result| result.missing).collect();
        assert_eq!(missing, [true, false, false, false, false, true]);
        assert!(batch
            .results
            .iter()
            .take(3)
            .all(|result| !result.verified()));
        assert_eq!(batch.results[0].warnings, [GONE]);
        assert_eq!(batch.results[0].status, None);
        // The answer is cached, the failures are asked again.
        let again = github.statuses(&store, &[issues[0], issues[5]], Freshness::Default, time())?;
        assert!(again.results.iter().all(|result| result.missing));
        assert_eq!(github.requests(), 1);

        // A Wave record without a usable reference cannot be checked at all.
        let unusable = [
            None,
            Some(("bad repo".to_owned(), 1)),
            Some(("o/r".to_owned(), 0)),
        ];
        let batch = github
            .client
            .statuses(&store, &unusable, Freshness::Default, time())?;
        assert!(batch
            .results
            .iter()
            .all(|result| result.missing && !result.verified()));
        assert_eq!(github.requests(), 1);

        // REST: no such issue (404), a deleted one (410), or a pull request.
        let pull = json!({"state": "open", "pull_request": {"html_url": "https://github.com/o/r/pull/17"}});
        for (status, body) in [(404, json!({})), (410, json!({})), (200, pull)] {
            let store = Store::memory()?;
            let github = scripted(20, None, [exchange(ISSUE, status, None, None, None, body)])?;
            for _ in 0..2 {
                let result = github
                    .client
                    .enrich(&store, "o/r", 17, Freshness::Default, time())?;
                assert!(result.missing && !result.verified(), "{status}");
                assert_eq!(result.status, None);
                assert_eq!(result.warnings.last().map(String::as_str), Some(GONE));
                assert_eq!(github.requests(), 1, "{status}");
            }
        }
        // An answer that took the last request of the budget is one all the
        // same: no older cached status stands in for it.
        let store = Store::memory()?;
        let free = GhIssueStatus::new("o/r", "open", [], []);
        cache_status(&store, "o/r", 17, Some(&free), time())?;
        let github = scripted(1, None, [exchange(ISSUE, 404, None, None, None, json!({}))])?;
        let later = time() + TimeDelta::minutes(1);
        let batch = github.statuses(&store, &[("o/r", 17)], Freshness::Fresh, later)?;
        assert!(batch.results[0].missing && !batch.budget_exhausted);
        assert_eq!(batch.results[0].status, None);
        // It replaces that status for the runs that follow, too.
        for freshness in [Freshness::Default, Freshness::Offline] {
            let batch = github.statuses(&store, &[("o/r", 17)], freshness, later)?;
            assert!(batch.results[0].missing, "{freshness:?}");
            assert_eq!(batch.results[0].status, None);
        }
        assert_eq!(github.requests(), 1);

        // A refusal or a failed request is not an answer about the issue.
        for refused in [
            exchange(ISSUE, 403, None, None, None, json!({})),
            exchange(ISSUE, 200, None, None, None, Value::Null).unreachable(),
        ] {
            let store = Store::memory()?;
            let github = scripted(20, None, [refused])?;
            let result = github
                .client
                .enrich(&store, "o/r", 17, Freshness::Default, time())?;
            assert!(!result.missing && !result.verified());
        }
        // Nor is an old "no such issue" whose refresh failed.
        let store = Store::memory()?;
        let github = scripted(
            20,
            None,
            [
                exchange(ISSUE, 404, None, None, None, json!({})),
                exchange(ISSUE, 200, None, None, None, Value::Null).unreachable(),
            ],
        )?;
        assert!(
            github
                .client
                .enrich(&store, "o/r", 17, Freshness::Default, time())?
                .missing
        );
        let later = time() + TimeDelta::hours(2);
        let stale = github
            .client
            .enrich(&store, "o/r", 17, Freshness::Default, later)?;
        assert!(!stale.missing && !stale.verified());
        Ok(())
    }

    #[test]
    fn the_batch_query_reads_recent_comments_and_counts_drips_applications() -> Result<()> {
        let (body, _) = batch_query(&[("o/r", 1)]);
        let query = body["query"].as_str().unwrap();
        assert!(
            query.contains(
                "comments(last:20){pageInfo{hasPreviousPage} nodes{createdAt body author{__typename login}}}"
            ),
            "{query}"
        );
        assert_eq!(query.matches('{').count(), query.matches('}').count());

        let store = Store::memory()?;
        let comment = |login: &str, kind: &str, at: &str, text: &str| json!({"createdAt": at, "body": text, "author": {"__typename": kind, "login": login}});
        let phrase = "has applied to work on this issue";
        let mut applied = untouched();
        applied["comments"] = json!({"pageInfo": {"hasPreviousPage": true}, "nodes": [
            comment("alice", "User", "2026-12-15T10:00:00Z", phrase),
            comment("drips", "Bot", "2026-12-15T11:00:00Z", phrase),
            comment("bob", "User", "2026-12-16T09:30:00Z", "Bob HAS APPLIED to work on this issue."),
            comment("carol", "User", "2026-12-16T10:00:00Z", "> bob has applied to work on this issue\n\nany update?"),
            {"createdAt": "2026-12-16T10:30:00Z", "body": phrase, "author": null},
        ]});
        let mut quiet = untouched();
        quiet["comments"] = json!({"pageInfo": {"hasPreviousPage": false}, "nodes": []});
        let github = scripted(
            5,
            Some("fixture-token"),
            [graphql(json!({"data": {"r0": {
                "i1": applied, "i2": quiet, "i3": untouched(),
            }}}))],
        )?;
        let batch = github.statuses(
            &store,
            &[("o/r", 1), ("o/r", 2), ("o/r", 3)],
            Freshness::Default,
            time(),
        )?;
        let status = |index: usize| batch.results[index].status.clone().unwrap();
        // Applicants never take the issue.
        assert_eq!(status(0).available, Some(true));
        assert_eq!(
            status(0).applications,
            Some(Box::new(GhApplications {
                count: 2,
                applicants: vec!["alice".into(), "bob".into()],
                first_at: Some("2026-12-15T10:00:00Z".parse()?),
                latest_at: Some("2026-12-16T09:30:00Z".parse()?),
                truncated: true,
            }))
        );
        assert_eq!(
            status(1).applications,
            Some(Box::new(GhApplications::default()))
        );
        // A node without comments still answers for availability.
        assert_eq!(status(2).applications, None);
        assert_eq!(status(2).available, Some(true));

        // The cache keeps them for the next run.
        let cached = github.statuses(&store, &[("o/r", 1)], Freshness::Offline, time())?;
        assert_eq!(cached.results[0].status, Some(status(0)));
        assert_eq!(github.requests(), 1);
        Ok(())
    }

    #[test]
    fn the_rest_timeline_supplies_applications_without_extra_requests() -> Result<()> {
        let store = Store::memory()?;
        let github = scripted(
            5,
            None,
            [
                exchange(ISSUE, 200, None, None, None, json!({"state": "open"})),
                exchange(
                    TIMELINE,
                    200,
                    None,
                    None,
                    None,
                    json!([
                        {"event": "commented", "created_at": "2026-12-16T08:00:00Z",
                         "user": {"login": "alice", "type": "User"},
                         "body": "@alice has applied to work on this issue"},
                        {"event": "commented", "created_at": "2026-12-16T09:00:00Z",
                         "user": {"login": "wave-bot[bot]", "type": "Bot"},
                         "body": "has applied to work on this issue"},
                        {"event": "labeled", "created_at": "2026-12-16T09:30:00Z",
                         "actor": {"login": "maintainer"}},
                    ]),
                ),
            ],
        )?;
        let result = github
            .client
            .enrich(&store, "o/r", 17, Freshness::Default, time())?;
        assert_eq!(github.requests(), 2);
        let status = result.status.unwrap();
        assert_eq!(status.available, Some(true));
        let applications = status.applications.unwrap();
        assert_eq!(applications.applicants, ["alice"]);
        assert_eq!(applications.first_at, applications.latest_at);
        assert_eq!(
            applications.latest_at,
            Some("2026-12-16T08:00:00Z".parse()?)
        );
        assert!(!applications.truncated);
        Ok(())
    }

    #[test]
    fn applicant_waves_share_one_batch_and_refresh_only_legacy_summaries() -> Result<()> {
        let store = Store::memory()?;
        let now = time();
        let wave = ApplicantWave {
            number: 2,
            since: now - TimeDelta::hours(1),
            until: now + TimeDelta::hours(1),
        };
        let mut carryover = untouched();
        carryover["comments"] = json!({"pageInfo":{"hasPreviousPage":false},"nodes":[
            {"author":{"login":"alice"}, "body":applications::APPLICATION_PHRASE,
             "createdAt": now - TimeDelta::hours(2)}
        ]});
        let mut incomplete = carryover.clone();
        incomplete["comments"]["nodes"][0]["createdAt"] = json!("invalid");
        let mut truncated = carryover.clone();
        truncated["comments"]["pageInfo"]["hasPreviousPage"] = json!(true);
        let github = scripted(
            1,
            Some("fixture-token"),
            [graphql(json!({"data":{"r0":{
                "i1":carryover, "i2":incomplete, "i3":truncated
            }}}))],
        )?;
        let issues = [1, 2, 3, 4].map(|n| Some(("o/r".into(), n)));
        // Even an ordinary read keeps the evidence. An old summary,
        // however, cannot answer the scoped question.
        let original = github
            .client
            .statuses(&store, &issues[..3], Freshness::Default, now)?;
        let old = original.results[0].observed().unwrap();
        assert_eq!(old.applicant_history(None).unwrap().count, 1);
        assert!(old.wave_applications.is_none());
        cache_status(&store, "o/r", 4, Some(old), now)?;
        let pending =
            github
                .client
                .pending_for_wave(&store, &issues, Freshness::Default, now, wave)?;
        assert_eq!(
            (pending.fetch, pending.cached, pending.requests()),
            (1, 3, 1)
        );
        for freshness in [Freshness::Offline, Freshness::Default] {
            let batch = github
                .client
                .statuses_for_wave(&store, &issues, freshness, now, wave, None)?;
            let scoped = |i: usize| {
                batch.results[i]
                    .observed()
                    .unwrap()
                    .applicant_history(Some(wave))
            };
            assert_eq!(scoped(0).unwrap().at_most(0), Some(true));
            assert_eq!(scoped(1).unwrap().at_most(0), None);
            assert_eq!(scoped(2).unwrap().at_most(0), None);
            assert!(scoped(3).is_none());
            assert_eq!(batch.budget_exhausted, freshness == Freshness::Default);
        }
        assert_eq!(github.requests(), 1);
        let refresh = scripted(
            1,
            Some("fixture-token"),
            [graphql(json!({"data":{"r0":{"i4":carryover}}}))],
        )?;
        let refreshed = refresh.client.statuses_for_wave(
            &store,
            &issues,
            Freshness::Default,
            now,
            wave,
            None,
        )?;
        assert_eq!(
            refreshed.results[3]
                .observed()
                .unwrap()
                .wave_applications
                .as_ref()
                .unwrap()
                .count,
            0
        );
        assert_eq!(refresh.requests(), 1);
        assert_eq!(refresh.posted(0).0.matches(":issue(").count(), 1);
        let previous = ApplicantWave {
            number: 1,
            since: now - TimeDelta::days(1),
            until: wave.since,
        };
        let warm = refresh.client.statuses_for_wave(
            &store,
            &issues,
            Freshness::Default,
            now,
            previous,
            None,
        )?;
        assert_eq!(
            warm.results[3]
                .observed()
                .unwrap()
                .applicant_history(Some(previous))
                .unwrap()
                .applicants,
            ["alice"]
        );
        assert_eq!(refresh.requests(), 1);
        let published = serde_json::to_value(&warm.results[3])?;
        assert!(published.get("application_events").is_none());
        assert!(published["status"].get("application_events").is_none());
        let key = status_key("o/r", 4)?;
        let mut broken = read_cache(&store, &key)?.unwrap();
        broken.body["application_events"] = json!([]);
        write_cache(&store, &key, &broken)?;
        let offline = refresh.client.statuses_for_wave(
            &store,
            &issues[3..],
            Freshness::Offline,
            now,
            previous,
            None,
        )?;
        let partial = offline.results[0].observed().unwrap();
        assert!(partial.wave_applications.is_none());
        assert_eq!(partial.applicant_history(None), old.applicant_history(None));
        Ok(())
    }

    #[test]
    fn a_recent_rest_sample_cannot_cross_a_wave_boundary() -> Result<()> {
        let store = Store::memory()?;
        let now = time();
        let issues = [Some(("o/r".into(), 17)), Some(("o/r".into(), 18))];
        let wave = ApplicantWave {
            number: 1,
            since: now,
            until: now + TimeDelta::seconds(1),
        };
        let github = scripted(
            6,
            None,
            [
                exchange(ISSUE, 200, None, Some("i"), None, json!({"state":"open"})),
                exchange(
                    TIMELINE,
                    200,
                    None,
                    Some("t"),
                    None,
                    json!([{
                        "event": "commented", "created_at": now - TimeDelta::days(1),
                        "user": {"login":"alice"}, "body": applications::APPLICATION_PHRASE
                    }]),
                ),
                exchange(ISSUE, 304, Some("i"), None, None, Value::Null),
                exchange(TIMELINE, 304, Some("t"), None, None, Value::Null),
                exchange(ISSUE, 304, Some("i"), None, None, Value::Null),
                exchange(TIMELINE, 304, Some("t"), None, None, Value::Null),
            ],
        )?;
        github.client.statuses(
            &store,
            &issues[..1],
            Freshness::Default,
            now - TimeDelta::seconds(1),
        )?;
        for at in [wave.since, wave.until] {
            let offline = github.client.statuses_for_wave(
                &store,
                &issues[..1],
                Freshness::Offline,
                at,
                wave,
                None,
            )?;
            assert!(offline.results[0]
                .observed()
                .unwrap()
                .wave_applications
                .is_none());
            let pending = github.client.pending_for_wave(
                &store,
                &issues[..1],
                Freshness::Default,
                at,
                wave,
            )?;
            assert_eq!(pending.fetch, 1);
            let online = github.client.statuses_for_wave(
                &store,
                &issues,
                Freshness::Default,
                at,
                wave,
                Some((1, Some(0), true)),
            )?;
            assert_eq!(online.results.len(), 1);
            assert!(!online.budget_exhausted);
            assert_eq!(
                online.results[0]
                    .observed()
                    .unwrap()
                    .applicant_history(None)
                    .unwrap()
                    .count,
                1
            );
            assert_eq!(
                online.results[0]
                    .observed()
                    .unwrap()
                    .applicant_history(Some(wave))
                    .unwrap()
                    .at_most(0),
                Some(true)
            );
        }
        assert_eq!(github.requests(), 6);
        Ok(())
    }

    #[test]
    fn applicant_bound_waits_for_all_rest_pages_and_resumes_after_exhaustion() -> Result<()> {
        let store = Store::memory()?;
        let issues = [Some(("o/r".into(), 17))];
        let first = exchange(
            TIMELINE,
            200,
            None,
            None,
            Some(format!("<{PAGE_TWO}>; rel=\"next\"")),
            json!([{"event": "commented", "created_at": "2026-11-22T08:00:00Z",
                "user": {"login": "ALICE", "type": "User"},
                "body": "has applied to work on this issue"}]),
        );
        let interrupted = scripted(
            2,
            None,
            [
                exchange(ISSUE, 200, None, None, None, json!({"state": "open"})),
                first,
            ],
        )?;
        let batch = interrupted.client.statuses_for_applicants(
            &store,
            &issues,
            Freshness::Default,
            time(),
            None,
        )?;
        assert!(batch.budget_exhausted);
        assert!(batch.results[0].observed().is_none());

        let resumed = scripted(
            1,
            None,
            [exchange(
                PAGE_TWO,
                200,
                None,
                None,
                None,
                json!([
                    {"event": "commented", "created_at": "2026-11-23T08:00:00Z",
                     "user": {"login": "bob", "type": "User"},
                     "body": "has applied to work on this issue"},
                    {"event": "commented", "created_at": "2026-11-23T09:00:00Z",
                     "user": {"login": "alice", "type": "User"},
                     "body": "has applied to work on this issue"}
                ]),
            )],
        )?;
        let batch = resumed.client.statuses_for_applicants(
            &store,
            &issues,
            Freshness::Default,
            time(),
            None,
        )?;
        assert!(!batch.budget_exhausted);
        let found = batch.results[0]
            .observed()
            .and_then(|s| s.applications.as_deref())
            .unwrap();
        assert_eq!(found.applicants, ["ALICE", "bob"]);
        assert_eq!(found.at_most(2), Some(true));
        assert_eq!(found.first_at, Some("2026-11-22T08:00:00Z".parse()?));
        assert_eq!(found.latest_at, Some("2026-11-23T09:00:00Z".parse()?));
        assert_eq!(resumed.requests(), 1);
        Ok(())
    }

    #[test]
    fn applicant_lookahead_stops_at_the_first_gap_after_a_full_page() -> Result<()> {
        let store = Store::memory()?;
        let cached = |count, truncated| GhIssueStatus {
            applications: Some(Box::new(GhApplications {
                count,
                applicants: ["alice"]
                    .into_iter()
                    .map(str::to_owned)
                    .take(count as usize)
                    .collect(),
                first_at: (count != 0).then(time),
                latest_at: (count != 0).then(time),
                truncated,
            })),
            ..GhIssueStatus::new("o/r", "open", [], [])
        };
        cache_status(&store, "o/r", 16, Some(&cached(1, false)), time())?;
        cache_status(&store, "o/r", 18, Some(&cached(0, true)), time())?;
        let github = scripted(
            2,
            None,
            [
                exchange(ISSUE, 200, None, None, None, json!({"state": "open"})),
                exchange(TIMELINE, 200, None, None, None, json!([])),
            ],
        )?;
        let issues = [16, 17, 18, 19].map(|number| Some(("o/r".into(), number)));
        let batch = github.client.statuses_for_applicants(
            &store,
            &issues,
            Freshness::Default,
            time(),
            Some((1, 0, true)),
        )?;
        assert!(!batch.budget_exhausted);
        assert_eq!(github.requests(), 2);
        assert_eq!(batch.results.len(), 2);
        assert_eq!(
            batch.results[1]
                .observed()
                .and_then(|status| status.applications.as_deref())
                .and_then(|apps| apps.at_most(0)),
            Some(true)
        );
        Ok(())
    }

    #[test]
    fn statuses_cached_before_applications_were_read_still_load() -> Result<()> {
        let store = Store::memory()?;
        // A record as 0.5.0 cached it: no `applications` field.
        write_cache(
            &store,
            "status:o/r#17",
            &CachedPage {
                body: json!({"status": {
                    "state": "open", "assignees": [], "linked_prs": [], "prs": [],
                    "available": true, "taken_by": null,
                }}),
                etag: None,
                fetched_at: time(),
                next: None,
            },
        )?;
        let github = scripted(0, Some("fixture-token"), [])?;
        let result = github
            .client
            .enrich(&store, "o/r", 17, Freshness::Offline, time())?;
        assert!(result.verified());
        let status = result.status.unwrap();
        assert_eq!(status.applications, None);
        // And it serializes as before.
        assert!(serde_json::to_value(&status)?.get("applications").is_none());

        let issues = [Some(("o/r".into(), 17))];
        let pending = github
            .client
            .pending(&store, &issues, Freshness::Default, time())?;
        assert_eq!(pending.cached, 1);
        let pending =
            github
                .client
                .pending_applicants(&store, &issues, Freshness::Default, time())?;
        assert_eq!(pending.fetch, 1);
        let offline = github.client.statuses_for_applicants(
            &store,
            &issues,
            Freshness::Offline,
            time(),
            None,
        )?;
        assert_eq!(offline.results[0].observed().unwrap().applications, None);
        assert_eq!(github.requests(), 0);

        let mut quiet = untouched();
        quiet["comments"] = json!({"pageInfo": {"hasPreviousPage": false}, "nodes": []});
        let refresh = scripted(
            1,
            Some("fixture-token"),
            [graphql(json!({"data": {"r0": {"i17": quiet}}}))],
        )?;
        let online = refresh.client.statuses_for_applicants(
            &store,
            &issues,
            Freshness::Default,
            time(),
            None,
        )?;
        let found = online.results[0].observed().unwrap().applications.as_ref();
        assert_eq!(found.and_then(|a| a.at_most(0)), Some(true));
        assert_eq!(refresh.requests(), 1);
        Ok(())
    }

    #[test]
    fn an_incomplete_comment_connection_cannot_establish_zero() {
        for nodes in [json!([null]), json!([{"author": {"login": "alice"}}])] {
            let comments = json!({"pageInfo": {"hasPreviousPage": false}, "nodes": nodes});
            let found = parse_applications(&comments).unwrap().summary();
            assert_eq!(found.at_most(0), None);
        }
    }

    #[test]
    fn legacy_projections_are_lower_bounds_until_refreshed() -> Result<()> {
        let store = Store::memory()?;
        for (number, history) in [
            (17, json!({"count": 0, "applicants": [], "latest_at": null})),
            (
                18,
                json!({"count": 1, "applicants": ["alice"], "latest_at": "2026-11-23T09:00:00Z"}),
            ),
        ] {
            let mut status = serde_json::to_value(GhIssueStatus::new("o/r", "open", [], []))?;
            status["applications"] = history;
            write_cache(
                &store,
                &status_key("o/r", number)?,
                &CachedPage {
                    body: json!({"status": status}),
                    etag: None,
                    fetched_at: time(),
                    next: None,
                },
            )?;
        }
        let issues = [17, 18].map(|number| Some(("o/r".into(), number)));
        let history = |result: &GitHubResult| {
            result
                .observed()
                .unwrap()
                .applications
                .as_ref()
                .unwrap()
                .clone()
        };
        for token in [None, Some("fixture-token")] {
            let github = scripted(0, token, [])?;
            let ordinary = github
                .client
                .statuses(&store, &issues, Freshness::Offline, time())?;
            assert!(!history(&ordinary.results[0]).truncated);
            for freshness in [Freshness::Offline, Freshness::Default] {
                let checked = github.client.statuses_for_applicants(
                    &store,
                    &issues,
                    freshness,
                    time(),
                    None,
                )?;
                assert_eq!(checked.budget_exhausted, freshness == Freshness::Default);
                assert_eq!(history(&checked.results[0]).at_most(0), None);
                assert_eq!(history(&checked.results[1]).at_most(0), Some(false));
                assert_eq!(history(&checked.results[1]).at_most(1), None);
            }
            assert_eq!(github.requests(), 0);
        }

        let mut quiet = untouched();
        quiet["comments"] = json!({"pageInfo": {"hasPreviousPage": false}, "nodes": []});
        let refresh = scripted(
            1,
            Some("fixture-token"),
            [graphql(
                json!({"data": {"r0": {"i17": quiet, "i18": quiet}}}),
            )],
        )?;
        let online = refresh.client.statuses_for_applicants(
            &store,
            &issues,
            Freshness::Default,
            time(),
            None,
        )?;
        assert_eq!(refresh.requests(), 1);
        assert_eq!(history(&online.results[0]).at_most(0), Some(true));
        let offline = refresh.client.statuses_for_applicants(
            &store,
            &issues,
            Freshness::Offline,
            time(),
            None,
        )?;
        assert_eq!(history(&offline.results[0]).at_most(0), Some(true));
        let published = serde_json::to_value(&offline.results[0])?;
        assert!(published.get("applicants_checked").is_none());
        assert!(published["status"].get("applicants_checked").is_none());
        Ok(())
    }

    #[test]
    fn a_newer_application_is_a_change_but_a_shifting_window_is_not() {
        let seen = |latest: Option<&str>| GhIssueStatus {
            applications: Some(Box::new(GhApplications {
                count: u64::from(latest.is_some()),
                applicants: latest.iter().map(|_| "alice".to_owned()).collect(),
                first_at: latest.map(|at| at.parse().unwrap()),
                latest_at: latest.map(|at| at.parse().unwrap()),
                truncated: false,
            })),
            ..GhIssueStatus::new("o/r", "open", [], [])
        };
        let unread = GhIssueStatus::new("o/r", "open", [], []);
        let first = seen(Some("2026-12-15T10:00:00Z"));
        let newer = seen(Some("2026-12-16T10:00:00Z"));
        assert!(seen(None).differs_from(&first));
        assert!(first.differs_from(&newer));
        assert!(!newer.differs_from(&first));
        assert!(!first.differs_from(&first.clone()));
        // Records that did not read comments compare as before.
        assert!(!unread.differs_from(&first) && !first.differs_from(&unread));
    }
}
