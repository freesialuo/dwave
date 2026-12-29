//! Repository merge health from GitHub: how quickly and how often a
//! repository merges pull requests, and from how many people, over the last
//! [`WINDOW_DAYS`] days.
//!
//! One GraphQL request covers up to [`BATCH_SIZE`] repositories (one alias
//! each). Each repository is cached in SQLite for the configured TTL, in the
//! table of cached GitHub responses under a `health:` key, so `--offline`
//! reads it back and `--fresh` asks again. Health needs a token: without one
//! nothing is requested and only cached health is shown.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::engine::Freshness;
use crate::filter::repo_name;
use crate::gateway::{BudgetExhausted, Gateway, GraphQlRequest};
use crate::github::{error_message, github_token, halt_reason};
use crate::store::Store;

/// The field `dwave repos --health` adds to each repository record: a
/// [`RepoHealth`] object with `healthy`, or `null` when health is unknown.
pub const HEALTH_FIELD: &str = "dwave_health";
/// The window the statistics cover, ending at the health's `as_of`.
pub const WINDOW_DAYS: u32 = 30;
/// Merged pull requests read per repository, most recently updated first.
pub const MERGED_SAMPLE: usize = 60;
/// Closed (unmerged) pull requests read per repository.
pub const CLOSED_SAMPLE: usize = 40;
/// Repositories per GraphQL request. Each asks for at most
/// [`MERGED_SAMPLE`] + [`CLOSED_SAMPLE`] pull requests, so a full batch reads
/// about 2,000 nodes: far below GitHub's node limit and quick to answer.
pub const BATCH_SIZE: usize = 20;

/// Reference thresholds behind [`RepoHealth::healthy`].
pub const HEALTHY_MEDIAN_HOURS: f64 = 12.0;
/// The median allowed for languages with slow builds and reviews.
pub const HEALTHY_MEDIAN_HOURS_SLOW: f64 = 48.0;
/// Languages held to [`HEALTHY_MEDIAN_HOURS_SLOW`].
pub const SLOW_LANGUAGES: [&str; 2] = ["Rust", "Go"];
pub const HEALTHY_OUTSIDE_AUTHORS: u64 = 8;
pub const HEALTHY_LAST_MERGE_DAYS: i64 = 10;

const KEY_PREFIX: &str = "health:";
const BUDGET_WARNING: &str =
    "request budget reached before GitHub reported the health of every repository; rerun to continue (fetched health stays cached), or raise --max-requests";
const NO_TOKEN: &str =
    "repository health needs a GitHub token (GraphQL); set GITHUB_TOKEN or GH_TOKEN, or run `gh auth login`. No GitHub request was made";

/// Merge statistics of one repository over the [`WINDOW_DAYS`] days before
/// `as_of`, from a sample of its most recently updated pull requests.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RepoHealth {
    pub as_of: DateTime<Utc>,
    pub window_days: u32,
    /// Pull requests merged in the window, within the sample.
    pub merged_prs: u64,
    /// The sample was full and all of it falls in the window, so more pull
    /// requests may have merged: `merged_prs` is a lower bound ("60+").
    pub merged_prs_capped: bool,
    /// Median hours from creation to merge of the merged pull requests.
    pub median_merge_hours: Option<f64>,
    /// 75th percentile (nearest rank) of the same.
    pub p75_merge_hours: Option<f64>,
    /// Distinct authors of the merged pull requests, other than the
    /// repository owner and bots.
    pub outside_authors: u64,
    /// Pull requests closed without merging in the window.
    pub closed_unmerged_prs: u64,
    /// As `merged_prs_capped`, for `closed_unmerged_prs`.
    pub closed_unmerged_capped: bool,
    /// `closed_unmerged / (merged + closed_unmerged)`; `null` with neither.
    pub closed_unmerged_share: Option<f64>,
    pub open_prs: u64,
    /// The latest merge in the sample, inside the window or not.
    pub last_merged_at: Option<DateTime<Utc>>,
    pub primary_language: Option<String>,
    pub archived: bool,
    pub owner: Option<String>,
}

impl RepoHealth {
    /// The statistics in one `repository` node of a health query, or `None`
    /// when the node lacks a part of the answer.
    pub fn from_node(node: &Value, as_of: DateTime<Utc>) -> Option<Self> {
        let merged = node["merged"]["nodes"].as_array()?;
        let closed = node["closed"]["nodes"].as_array()?;
        let open_prs = node["open"]["totalCount"].as_u64()?;
        let start = as_of - TimeDelta::days(i64::from(WINDOW_DAYS));
        let owner = node["owner"]["login"].as_str().map(str::to_owned);
        let in_window = |time: Option<DateTime<Utc>>| time.is_some_and(|time| time >= start);
        // A full sample whose every pull request was updated inside the
        // window may have left out more of them that were.
        let capped = |nodes: &[Value], size: usize| {
            nodes.len() >= size && nodes.iter().all(|pr| in_window(time(&pr["updatedAt"])))
        };

        let mut hours = Vec::new();
        let mut authors = BTreeSet::new();
        let mut last_merged_at = None;
        for pr in merged {
            let merged_at = time(&pr["mergedAt"]);
            last_merged_at = last_merged_at.max(merged_at);
            if !in_window(merged_at) {
                continue;
            }
            if let (Some(merged_at), Some(created_at)) = (merged_at, time(&pr["createdAt"])) {
                let seconds = (merged_at - created_at).num_seconds().max(0);
                hours.push(seconds as f64 / 3600.0);
            }
            if let Some(login) = outside_author(&pr["author"], owner.as_deref()) {
                authors.insert(login);
            }
        }
        let merged_prs = merged
            .iter()
            .filter(|pr| in_window(time(&pr["mergedAt"])))
            .count() as u64;
        let closed_unmerged_prs = closed
            .iter()
            .filter(|pr| in_window(time(&pr["closedAt"])))
            .count() as u64;
        let decided = merged_prs + closed_unmerged_prs;
        hours.sort_by(f64::total_cmp);
        Some(Self {
            as_of,
            window_days: WINDOW_DAYS,
            merged_prs,
            merged_prs_capped: capped(merged, MERGED_SAMPLE),
            median_merge_hours: median(&hours),
            p75_merge_hours: nearest_rank(&hours, 0.75).map(round_tenth),
            outside_authors: authors.len() as u64,
            closed_unmerged_prs,
            closed_unmerged_capped: capped(closed, CLOSED_SAMPLE),
            closed_unmerged_share: (decided > 0).then(|| {
                let share = closed_unmerged_prs as f64 / decided as f64;
                (share * 1000.0).round() / 1000.0
            }),
            open_prs,
            last_merged_at,
            primary_language: node["primaryLanguage"]["name"].as_str().map(str::to_owned),
            archived: node["isArchived"].as_bool().unwrap_or(false),
            owner,
        })
    }

    /// The median-merge threshold for the repository's language.
    pub fn median_threshold(&self) -> f64 {
        match &self.primary_language {
            Some(language) if SLOW_LANGUAGES.contains(&language.as_str()) => {
                HEALTHY_MEDIAN_HOURS_SLOW
            }
            _ => HEALTHY_MEDIAN_HOURS,
        }
    }

    /// Whether the repository meets every reference threshold at `now`: not
    /// archived, a median merge within [`Self::median_threshold`], at least
    /// [`HEALTHY_OUTSIDE_AUTHORS`] outside authors, and a merge within
    /// [`HEALTHY_LAST_MERGE_DAYS`] days. Unknown values fail.
    pub fn healthy(&self, now: DateTime<Utc>) -> bool {
        !self.archived
            && self
                .median_merge_hours
                .is_some_and(|median| median <= self.median_threshold())
            && self.outside_authors >= HEALTHY_OUTSIDE_AUTHORS
            && self
                .last_merged_at
                .is_some_and(|last| now - last <= TimeDelta::days(HEALTHY_LAST_MERGE_DAYS))
    }

    /// The JSON of [`HEALTH_FIELD`]: every field plus `healthy` at `now`.
    pub fn to_json(&self, now: DateTime<Utc>) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Some(fields) = value.as_object_mut() {
            fields.insert(
                "median_merge_hours".into(),
                json!(self.median_merge_hours.map(round_tenth)),
            );
            fields.insert("healthy".into(), self.healthy(now).into());
        }
        value
    }
}

fn time(value: &Value) -> Option<DateTime<Utc>> {
    value.as_str()?.parse().ok()
}

fn round_tenth(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// A pull request author's login in lower case, unless the author is gone,
/// the repository's owner, or a bot.
fn outside_author(author: &Value, owner: Option<&str>) -> Option<String> {
    let login = author["login"].as_str()?.to_ascii_lowercase();
    let bot = author["__typename"] == "Bot" || login.ends_with("[bot]");
    let own = owner.is_some_and(|owner| owner.eq_ignore_ascii_case(&login));
    (!bot && !own && !login.is_empty()).then_some(login)
}

/// The median of sorted values.
pub fn median(sorted: &[f64]) -> Option<f64> {
    let middle = sorted.len() / 2;
    match sorted.len() {
        0 => None,
        len if len % 2 == 1 => Some(sorted[middle]),
        _ => Some((sorted[middle - 1] + sorted[middle]) / 2.0),
    }
}

/// The nearest-rank percentile (`0 < fraction <= 1`) of sorted values.
pub fn nearest_rank(sorted: &[f64], fraction: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (fraction * sorted.len() as f64).ceil() as usize;
    sorted.get(rank.clamp(1, sorted.len()) - 1).copied()
}

/// What a health lookup did, for `meta.health_check`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct HealthCheck {
    /// Repositories whose health was asked for.
    pub repos: u64,
    /// Answered by the cache within the TTL.
    pub cached: u64,
    /// Fetched from GitHub in this run.
    pub fetched: u64,
    /// Answered by an expired cache entry because no fetch was possible.
    pub stale: u64,
    /// Without health: never fetched, failed, or not on GitHub.
    pub unavailable: u64,
    /// GraphQL requests this lookup made.
    pub requests: u64,
    /// Repositories per GraphQL request.
    pub batch_size: u64,
    /// Whether a token was available when one was needed (`null` when the
    /// cache answered every repository and no token was looked up).
    pub authenticated: Option<bool>,
    /// With `--sort merge-speed`: the repositories ranked, taken from the
    /// top of the base order, and how many matched in all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Candidates>,
}

/// The candidate set `--sort merge-speed` ranks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Candidates {
    /// The order the candidates were taken in: `issues`, `stars`, `forks`,
    /// `available`, `weighted`, or `name_match` for a search.
    pub order: String,
    /// The `--candidates` bound.
    pub limit: u64,
    /// Candidates ranked.
    pub ranked: u64,
    /// Repositories matching the search and languages.
    pub matching: u64,
}

/// The health of each repository asked for, in order.
#[derive(Debug, Default)]
pub struct HealthBatch {
    pub results: Vec<Option<RepoHealth>>,
    pub partial: bool,
    pub warnings: Vec<String>,
    pub check: HealthCheck,
}

impl HealthBatch {
    /// Sets [`HEALTH_FIELD`] on each record, which must be the records whose
    /// names were looked up, in the same order.
    pub fn annotate(&self, records: &mut [Value], now: DateTime<Utc>) {
        for (record, health) in records.iter_mut().zip(&self.results) {
            let value = health
                .as_ref()
                .map_or(Value::Null, |health| health.to_json(now));
            if let Some(fields) = record.as_object_mut() {
                fields.insert(HEALTH_FIELD.into(), value);
            }
        }
    }
}

/// The repository names of `records`, as [`HealthClient::health`] takes them.
pub fn record_names(records: &[Value]) -> Vec<Option<String>> {
    records
        .iter()
        .map(|record| repo_name(record).map(str::to_owned))
        .collect()
}

/// Orders annotated records by median merge hours, fastest first, with
/// unknown medians last. Ties fall back to more merged pull requests, Wave's
/// issue count, then the name.
pub fn sort_by_merge_speed(records: &mut [Value]) {
    records.sort_by(|a, b| {
        let key = |record: &Value| {
            let health = &record[HEALTH_FIELD];
            (
                health["median_merge_hours"].as_f64(),
                health["merged_prs"].as_u64().unwrap_or(0),
                record["issueCount"].as_u64(),
                repo_name(record).unwrap_or_default().to_lowercase(),
            )
        };
        let (a_median, a_merged, a_issues, a_name) = key(a);
        let (b_median, b_merged, b_issues, b_name) = key(b);
        let median = match (a_median, b_median) {
            (Some(a), Some(b)) => a.total_cmp(&b),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        };
        median
            .then(b_merged.cmp(&a_merged))
            .then(b_issues.cmp(&a_issues))
            .then(a_name.cmp(&b_name))
    });
}

/// GitHub requests a lookup of `repos` uncached repositories takes.
pub fn requests_for(repos: usize) -> usize {
    repos.div_ceil(BATCH_SIZE)
}

pub struct HealthClient {
    gateway: Arc<Gateway>,
    ttl: Duration,
    token: OnceLock<Option<String>>,
}

/// A cached health entry: the statistics, or `None` when GitHub reported
/// that the repository does not exist (or cannot be seen).
struct Cached {
    health: Option<RepoHealth>,
    fetched_at: DateTime<Utc>,
}

enum Outcome {
    Found(RepoHealth),
    Missing,
    Failed(String),
}

impl HealthClient {
    /// A client that takes the token from `GITHUB_TOKEN`, `GH_TOKEN`, or
    /// `gh auth token`, the first time one is needed.
    pub fn new(gateway: Arc<Gateway>, ttl: Duration) -> Self {
        Self {
            gateway,
            ttl,
            token: OnceLock::new(),
        }
    }

    /// A client with the caller's token; `None` makes no requests.
    pub fn with_token(gateway: Arc<Gateway>, ttl: Duration, token: Option<String>) -> Self {
        let client = Self::new(gateway, ttl);
        client
            .token
            .set(token)
            .expect("a new client has no token yet");
        client
    }

    /// The health of each repository (`owner/name`, `None` for a record
    /// without one). Health cached within the TTL costs nothing; the rest is
    /// fetched [`BATCH_SIZE`] repositories per request, within the gateway's
    /// budget. What cannot be fetched falls back to expired cache entries.
    pub fn health(
        &self,
        store: &Store,
        repos: &[Option<String>],
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<HealthBatch> {
        let mut batch = HealthBatch {
            check: HealthCheck {
                repos: repos.len() as u64,
                batch_size: BATCH_SIZE as u64,
                ..HealthCheck::default()
            },
            ..HealthBatch::default()
        };
        // One lookup per distinct repository, in first-seen order.
        let mut keys: BTreeMap<String, usize> = BTreeMap::new();
        let mut order: Vec<(String, String)> = Vec::new();
        let mut slots: Vec<Option<usize>> = Vec::with_capacity(repos.len());
        let mut invalid = 0;
        for repo in repos {
            let key = repo.as_deref().and_then(valid_repo);
            slots.push(key.map(|key| {
                *keys.entry(key.clone()).or_insert_with(|| {
                    order.push((key, repo.clone().unwrap_or_default()));
                    order.len() - 1
                })
            }));
            invalid += usize::from(repo.as_deref().and_then(valid_repo).is_none());
        }
        if invalid > 0 {
            batch.warnings.push(format!(
                "{invalid} repositories have no usable GitHub name, so their health is unknown"
            ));
        }

        // Answer from the cache what needs no request, and collect the rest.
        let mut cached: Vec<Option<Cached>> = Vec::with_capacity(order.len());
        let mut answers: Vec<Option<Outcome>> = Vec::with_capacity(order.len());
        let mut wanted = Vec::new();
        // The oldest expired entry that answers for a repository.
        let mut stale_since: Option<DateTime<Utc>> = None;
        for (index, (key, _)) in order.iter().enumerate() {
            let entry = read(store, key)?;
            let as_of = entry.as_ref().map(|entry| entry.fetched_at);
            let answer = if freshness.allows_fetch(as_of, self.ttl, now) {
                wanted.push(index);
                None
            } else {
                entry.as_ref().map(|entry| {
                    if entry.health.is_some()
                        && Freshness::Default.allows_fetch(as_of, self.ttl, now)
                    {
                        // Offline past the TTL.
                        batch.check.stale += 1;
                        stale_since = stale_since.min(as_of).or(as_of);
                    } else {
                        batch.check.cached += 1;
                    }
                    entry
                        .health
                        .clone()
                        .map_or(Outcome::Missing, Outcome::Found)
                })
            };
            answers.push(answer);
            cached.push(entry);
        }

        let mut stopped = None;
        let requests_before = self.gateway.metrics().requests;
        if !wanted.is_empty() {
            let token = self.token.get_or_init(github_token);
            batch.check.authenticated = Some(token.is_some());
            match token {
                None => stopped = Some(NO_TOKEN.to_owned()),
                Some(token) => {
                    for chunk in wanted.chunks(BATCH_SIZE) {
                        let names: Vec<&str> =
                            chunk.iter().map(|&index| order[index].0.as_str()).collect();
                        let outcomes = match self.fetch(token, &names, now)? {
                            Ok(outcomes) => outcomes,
                            Err(reason) => {
                                stopped = Some(reason);
                                break;
                            }
                        };
                        for (&index, outcome) in chunk.iter().zip(outcomes) {
                            match &outcome {
                                Outcome::Found(health) => {
                                    write(store, &order[index].0, Some(health), now)?;
                                    batch.check.fetched += 1;
                                }
                                Outcome::Missing => {
                                    write(store, &order[index].0, None, now)?;
                                    batch.check.fetched += 1;
                                }
                                Outcome::Failed(_) => {}
                            }
                            answers[index] = Some(outcome);
                        }
                    }
                }
            }
        }

        // A repository without an answer falls back to an expired entry.
        let mut unanswered = 0;
        let mut missing = Vec::new();
        let mut failures = Vec::new();
        let mut results = Vec::with_capacity(order.len());
        for (index, answer) in answers.into_iter().enumerate() {
            match answer {
                Some(Outcome::Found(health)) => {
                    results.push(Some(health));
                    continue;
                }
                Some(Outcome::Missing) => {
                    missing.push(order[index].1.clone());
                    results.push(None);
                    continue;
                }
                Some(Outcome::Failed(reason)) => failures.push(reason),
                None => {}
            }
            match &cached[index] {
                Some(Cached {
                    health: Some(health),
                    fetched_at,
                }) => {
                    batch.check.stale += 1;
                    stale_since = stale_since.min(Some(*fetched_at)).or(Some(*fetched_at));
                    results.push(Some(health.clone()));
                }
                _ => {
                    unanswered += 1;
                    batch.partial = true;
                    results.push(None);
                }
            }
        }

        if let Some(reason) = stopped {
            batch.partial = true;
            batch.warnings.push(reason);
        }
        // A query that failed as a whole fails every repository in it alike.
        for failure in failures {
            batch.partial = true;
            if !batch.warnings.contains(&failure) {
                batch.warnings.push(failure);
            }
        }
        if !missing.is_empty() {
            batch.warnings.push(format!(
                "GitHub has no repository {} (renamed, deleted, or private), so its health is unknown",
                missing.join(", ")
            ));
        }
        if let Some(since) = stale_since {
            batch.warnings.push(format!(
                "using stale repository health from {}",
                since.to_rfc3339_opts(SecondsFormat::Secs, true)
            ));
        }
        if unanswered > 0 {
            batch.warnings.push(if freshness == Freshness::Offline {
                format!("no cached health for {unanswered} repositories in offline mode")
            } else {
                format!("health of {unanswered} repositories is unknown")
            });
        }

        batch.results = slots
            .into_iter()
            .map(|slot| slot.and_then(|slot| results[slot].clone()))
            .collect();
        batch.check.unavailable = batch
            .results
            .iter()
            .filter(|health| health.is_none())
            .count() as u64;
        batch.partial |= invalid > 0;
        // Every attempt, retries included, as the budget counts them.
        batch.check.requests = u64::from(
            self.gateway
                .metrics()
                .requests
                .saturating_sub(requests_before),
        );
        Ok(batch)
    }

    /// One GraphQL request for `repos`, answering each in order, or why no
    /// more requests should be made.
    fn fetch(
        &self,
        token: &str,
        repos: &[&str],
        now: DateTime<Utc>,
    ) -> Result<std::result::Result<Vec<Outcome>, String>> {
        let request = GraphQlRequest {
            bearer_token: token.to_owned(),
            body: serde_json::to_vec(&query(repos))?,
        };
        let response = match self.gateway.github_graphql::<Value>(&request) {
            Ok(response) => response,
            Err(error) if error.downcast_ref::<BudgetExhausted>().is_some() => {
                return Ok(Err(BUDGET_WARNING.to_owned()));
            }
            Err(error) => {
                return Ok(Err(health_reason(halt_reason(&error))));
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
            return Ok(Err(
                "GitHub's rate limit is used up; the health check stopped".into(),
            ));
        }
        let pathless = errors
            .iter()
            .find(|error| error["path"].as_array().is_none_or(|path| path.is_empty()));
        let Some(data) = body["data"].as_object().filter(|_| pathless.is_none()) else {
            let reason = pathless
                .or(errors.first())
                .map_or_else(|| "no data".to_owned(), error_message);
            let warning = format!("GitHub health query failed: {reason}");
            return Ok(Ok(repos
                .iter()
                .map(|_| Outcome::Failed(warning.clone()))
                .collect()));
        };
        Ok(Ok(repos
            .iter()
            .enumerate()
            .map(|(slot, repo)| {
                let alias = format!("r{slot}");
                let node = data.get(&alias).unwrap_or(&Value::Null);
                let error = errors.iter().find(|error| {
                    error["path"]
                        .as_array()
                        .and_then(|path| path.first())
                        .is_some_and(|at| *at == alias)
                });
                match (node.is_null(), error) {
                    (true, Some(error)) if error["type"] == "NOT_FOUND" => Outcome::Missing,
                    (_, Some(error)) => Outcome::Failed(format!(
                        "GitHub could not report the health of {repo}: {}",
                        error_message(error)
                    )),
                    (true, None) => Outcome::Missing,
                    (false, None) => match RepoHealth::from_node(node, now) {
                        Some(health) => Outcome::Found(health),
                        None => Outcome::Failed(format!(
                            "GitHub returned unexpected health content for {repo}"
                        )),
                    },
                }
            })
            .collect()))
    }
}

/// A gateway failure, worded for the health check.
fn health_reason(reason: String) -> String {
    reason.replace("the check stopped", "the health check stopped")
}

/// The fields read for each repository.
fn fragment() -> String {
    format!(
        "fragment H on Repository{{nameWithOwner primaryLanguage{{name}} isArchived owner{{login}} \
         merged:pullRequests(states:MERGED,first:{MERGED_SAMPLE},orderBy:{{field:UPDATED_AT,direction:DESC}}){{nodes{{createdAt mergedAt updatedAt author{{__typename login}}}}}} \
         closed:pullRequests(states:CLOSED,first:{CLOSED_SAMPLE},orderBy:{{field:UPDATED_AT,direction:DESC}}){{nodes{{closedAt updatedAt}}}} \
         open:pullRequests(states:OPEN){{totalCount}}}}"
    )
}

/// One query for every repository, aliased `r0`, `r1`, ...; their names
/// travel as variables, never in the query text.
pub fn query(repos: &[&str]) -> Value {
    let mut declared = Vec::new();
    let mut selections = String::new();
    let mut variables = Map::new();
    for (slot, repo) in repos.iter().enumerate() {
        let (owner, name) = repo.split_once('/').unwrap_or((repo, ""));
        declared.push(format!("$o{slot}:String!,$n{slot}:String!"));
        variables.insert(format!("o{slot}"), owner.into());
        variables.insert(format!("n{slot}"), name.into());
        selections.push_str(&format!(
            "r{slot}:repository(owner:$o{slot},name:$n{slot}){{...H}} "
        ));
    }
    let query = format!(
        "query({}){{{selections}}} {}",
        declared.join(","),
        fragment()
    );
    json!({ "query": query, "variables": variables })
}

/// `owner/name` in lower case, when both parts are plain GitHub names.
fn valid_repo(repo: &str) -> Option<String> {
    let (owner, name) = repo.trim().split_once('/')?;
    let valid = |part: &str| {
        !part.is_empty()
            && !matches!(part, "." | "..")
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    };
    (valid(owner) && valid(name)).then(|| format!("{owner}/{name}").to_ascii_lowercase())
}

fn read(store: &Store, key: &str) -> Result<Option<Cached>> {
    let row: Option<(String, String)> = store
        .conn
        .query_row(
            "SELECT body,fetched_at FROM github_cache WHERE url=?1",
            [format!("{KEY_PREFIX}{key}")],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    row.map(|(body, fetched_at)| {
        let body: Value = serde_json::from_str(&body).context("invalid cached health")?;
        Ok(Cached {
            health: serde_json::from_value(body["health"].clone())
                .context("invalid cached health")?,
            fetched_at: fetched_at.parse().context("invalid health timestamp")?,
        })
    })
    .transpose()
}

fn write(
    store: &Store,
    key: &str,
    health: Option<&RepoHealth>,
    fetched_at: DateTime<Utc>,
) -> Result<()> {
    store.conn.execute(
        "INSERT INTO github_cache(url,etag,body,fetched_at,next) VALUES(?1,NULL,?2,?3,NULL)
         ON CONFLICT(url) DO UPDATE SET body=excluded.body,fetched_at=excluded.fetched_at
         WHERE excluded.fetched_at>=github_cache.fetched_at",
        params![
            format!("{KEY_PREFIX}{key}"),
            serde_json::to_string(&json!({ "health": health }))?,
            fetched_at.to_rfc3339_opts(SecondsFormat::Nanos, true),
        ],
    )?;
    Ok(())
}

/// Stores `health` for `repo` as a lookup at its `as_of` would, or records
/// that GitHub has no such repository when `None`. For seeding a cache.
pub fn cache_health(
    store: &Store,
    repo: &str,
    health: Option<&RepoHealth>,
    as_of: DateTime<Utc>,
) -> Result<()> {
    let key = valid_repo(repo).context("invalid GitHub repository name")?;
    write(store, &key, health, as_of)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use reqwest::header::HeaderMap;
    use reqwest::Url;

    use super::*;
    use crate::gateway::{GetRequest, HostPolicy, HttpResponse, HttpTransport, TransportError};

    const TTL: Duration = Duration::from_secs(12 * 60 * 60);

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn now() -> DateTime<Utc> {
        at("2026-12-16T12:00:00Z")
    }

    fn merged(created: &str, merged: &str, author: Value) -> Value {
        json!({ "createdAt": created, "mergedAt": merged, "updatedAt": merged, "author": author })
    }

    fn user(login: &str) -> Value {
        json!({ "__typename": "User", "login": login })
    }

    fn node(merged: Vec<Value>, closed: Vec<Value>) -> Value {
        json!({
            "nameWithOwner": "Org/project",
            "primaryLanguage": { "name": "TypeScript" },
            "isArchived": false,
            "owner": { "login": "Org" },
            "merged": { "nodes": merged },
            "closed": { "nodes": closed },
            "open": { "totalCount": 7 },
        })
    }

    #[test]
    fn threshold_uses_unrounded_median_after_cache_roundtrip() -> Result<()> {
        let store = Store::memory()?;
        for (language, limit) in [("TypeScript", 12), ("Rust", 48)] {
            for extra_minutes in [0, 2] {
                let merged_at = now() - TimeDelta::days(1);
                let created =
                    merged_at - TimeDelta::hours(limit) - TimeDelta::minutes(extra_minutes);
                let prs = (0..8)
                    .map(|i| {
                        merged(
                            &created.to_rfc3339(),
                            &merged_at.to_rfc3339(),
                            user(&format!("author{i}")),
                        )
                    })
                    .collect();
                let mut data = node(prs, vec![]);
                data["primaryLanguage"]["name"] = json!(language);
                let health = RepoHealth::from_node(&data, now()).unwrap();
                cache_health(&store, "org/demo", Some(&health), now())?;
                let saved = read(&store, "org/demo")?.unwrap().health.unwrap();
                assert_eq!(
                    saved.to_json(now())["median_merge_hours"],
                    json!(limit as f64)
                );
                assert_eq!(saved.healthy(now()), extra_minutes == 0);
            }
        }
        Ok(())
    }

    #[test]
    fn budget_stop_with_stale_health_for_every_repo_is_partial() -> Result<()> {
        let store = Store::memory()?;
        let old = sample("Rust", 2.0, 8, "2026-12-15T00:00:00Z");
        cache_health(&store, "org/demo", Some(&old), now() - TimeDelta::days(1))?;
        let (github, _) = client(0, Some("token"), vec![]);
        let result = github.health(&store, &repos(&["org/demo"]), Freshness::Default, now())?;
        assert_eq!(result.results, [Some(old)]);
        assert_eq!(result.check.stale, 1);
        assert!(result.warnings.iter().any(|w| w == BUDGET_WARNING));
        assert!(result.partial);
        Ok(())
    }

    #[test]
    fn statistics_cover_the_window_and_leave_out_the_owner_and_bots() {
        let health = RepoHealth::from_node(
            &node(
                vec![
                    merged("2026-12-10T00:00:00Z", "2026-12-10T06:00:00Z", user("alice")),
                    merged("2026-12-01T00:00:00Z", "2026-12-02T00:00:00Z", user("bob")),
                    // The owner and bots merge too, but are not outside authors.
                    merged("2026-12-14T00:00:00Z", "2026-12-14T02:00:00Z", user("org")),
                    merged(
                        "2026-12-12T00:00:00Z",
                        "2026-12-12T01:00:00Z",
                        json!({ "__typename": "Bot", "login": "dependabot" }),
                    ),
                    merged(
                        "2026-12-12T00:00:00Z",
                        "2026-12-12T01:00:00Z",
                        user("renovate[bot]"),
                    ),
                    // A deleted account, and the same login in another case.
                    merged("2026-12-05T00:00:00Z", "2026-12-05T03:00:00Z", Value::Null),
                    merged("2026-12-06T00:00:00Z", "2026-12-06T04:00:00Z", user("ALICE")),
                    // Merged before the window: only the last merge sees it.
                    merged("2026-09-01T00:00:00Z", "2026-10-01T00:00:00Z", user("carol")),
                ],
                vec![
                    json!({ "closedAt": "2026-12-15T00:00:00Z", "updatedAt": "2026-12-15T00:00:00Z" }),
                    json!({ "closedAt": "2026-11-20T00:00:00Z", "updatedAt": "2026-11-20T00:00:00Z" }),
                    json!({ "closedAt": "2026-11-01T00:00:00Z", "updatedAt": "2026-12-01T00:00:00Z" }),
                ],
            ),
            now(),
        )
        .unwrap();
        assert_eq!(health.merged_prs, 7);
        assert!(!health.merged_prs_capped);
        // Hours: 1, 1, 2, 3, 4, 6, 24.
        assert_eq!(health.median_merge_hours, Some(3.0));
        assert_eq!(health.p75_merge_hours, Some(6.0));
        assert_eq!(health.outside_authors, 2);
        assert_eq!(health.closed_unmerged_prs, 2);
        assert!(!health.closed_unmerged_capped);
        assert_eq!(health.closed_unmerged_share, Some(0.222));
        assert_eq!(health.open_prs, 7);
        assert_eq!(health.last_merged_at, Some(at("2026-12-14T02:00:00Z")));
        assert_eq!(health.primary_language.as_deref(), Some("TypeScript"));
        assert_eq!(health.owner.as_deref(), Some("Org"));
        assert_eq!(health.window_days, 30);

        // Nothing decided in the window: no median, no share.
        let idle = RepoHealth::from_node(&node(vec![], vec![]), now()).unwrap();
        assert_eq!(
            (
                idle.merged_prs,
                idle.median_merge_hours,
                idle.p75_merge_hours
            ),
            (0, None, None)
        );
        assert_eq!(idle.closed_unmerged_share, None);
        assert_eq!(idle.last_merged_at, None);
        // A node without its pull requests is no answer.
        assert!(RepoHealth::from_node(&json!({ "open": { "totalCount": 1 } }), now()).is_none());
    }

    #[test]
    fn a_full_sample_inside_the_window_is_marked_as_a_lower_bound() {
        let full: Vec<Value> = (0..MERGED_SAMPLE)
            .map(|_| merged("2026-12-10T00:00:00Z", "2026-12-10T01:00:00Z", user("a")))
            .collect();
        let closed: Vec<Value> = (0..CLOSED_SAMPLE)
            .map(|_| json!({ "closedAt": "2026-12-10T00:00:00Z", "updatedAt": "2026-12-11T00:00:00Z" }))
            .collect();
        let health = RepoHealth::from_node(&node(full.clone(), closed.clone()), now()).unwrap();
        assert_eq!(health.merged_prs, 60);
        assert!(health.merged_prs_capped && health.closed_unmerged_capped);
        assert_eq!(health.closed_unmerged_share, Some(0.4));

        // The least recently updated one is older than the window: the
        // sample reaches past it, so nothing in the window was left out.
        let mut reaching = full;
        reaching[MERGED_SAMPLE - 1]["updatedAt"] = json!("2026-10-01T00:00:00Z");
        reaching[MERGED_SAMPLE - 1]["mergedAt"] = json!("2026-10-01T00:00:00Z");
        let health = RepoHealth::from_node(&node(reaching, closed[1..].to_vec()), now()).unwrap();
        assert_eq!(health.merged_prs, 59);
        assert!(!health.merged_prs_capped && !health.closed_unmerged_capped);
    }

    #[test]
    fn median_and_nearest_rank_percentiles() {
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[5.0]), Some(5.0));
        assert_eq!(median(&[1.0, 2.0, 10.0]), Some(2.0));
        assert_eq!(median(&[1.0, 2.0, 4.0, 10.0]), Some(3.0));
        assert_eq!(nearest_rank(&[], 0.75), None);
        assert_eq!(nearest_rank(&[7.0], 0.75), Some(7.0));
        assert_eq!(nearest_rank(&[1.0, 2.0, 3.0, 4.0], 0.75), Some(3.0));
        assert_eq!(nearest_rank(&[1.0, 2.0, 3.0, 4.0, 5.0], 0.75), Some(4.0));
    }

    fn sample(language: &str, median: f64, authors: u64, last: &str) -> RepoHealth {
        RepoHealth {
            as_of: now(),
            window_days: WINDOW_DAYS,
            merged_prs: 20,
            merged_prs_capped: false,
            median_merge_hours: Some(median),
            p75_merge_hours: Some(median * 2.0),
            outside_authors: authors,
            closed_unmerged_prs: 1,
            closed_unmerged_capped: false,
            closed_unmerged_share: Some(0.05),
            open_prs: 3,
            last_merged_at: Some(at(last)),
            primary_language: Some(language.into()),
            archived: false,
            owner: Some("org".into()),
        }
    }

    #[test]
    fn healthy_follows_the_reference_thresholds() {
        let recent = "2026-12-10T00:00:00Z";
        assert!(sample("TypeScript", 12.0, 8, recent).healthy(now()));
        assert!(!sample("TypeScript", 12.1, 8, recent).healthy(now()));
        // Rust and Go get 48 hours.
        assert!(sample("Rust", 40.0, 8, recent).healthy(now()));
        assert!(sample("Go", 48.0, 8, recent).healthy(now()));
        assert!(!sample("Go", 49.0, 8, recent).healthy(now()));
        assert!(!sample("Rust", 4.0, 7, recent).healthy(now()));
        assert!(sample("Rust", 4.0, 8, "2026-12-06T12:00:00Z").healthy(now()));
        assert!(!sample("Rust", 4.0, 8, "2026-12-06T11:59:00Z").healthy(now()));
        let archived = RepoHealth {
            archived: true,
            ..sample("Rust", 4.0, 8, recent)
        };
        assert!(!archived.healthy(now()));
        let unknown = RepoHealth {
            median_merge_hours: None,
            ..sample("Rust", 4.0, 8, recent)
        };
        assert!(!unknown.healthy(now()));
        let json = sample("Rust", 4.0, 8, recent).to_json(now());
        assert_eq!(json["healthy"], true);
        assert_eq!(json["median_merge_hours"], 4.0);
        assert_eq!(json["as_of"], "2026-12-16T12:00:00Z");
    }

    #[test]
    fn merge_speed_ranks_the_fastest_first_and_unknown_last() {
        let record = |name: &str, median: Option<f64>, merged: u64, issues: u64| {
            let health = median.map_or(
                Value::Null,
                |median| json!({ "median_merge_hours": median, "merged_prs": merged }),
            );
            json!({
                "issueCount": issues,
                "repo": { "gitHubRepoFullName": name },
                HEALTH_FIELD: health,
            })
        };
        let mut records = vec![
            record("a/unknown", None, 0, 99),
            record("b/slow", Some(30.0), 5, 1),
            record("c/fast", Some(2.0), 3, 1),
            record("d/fast-busier", Some(2.0), 9, 1),
            record("e/no-median", None, 0, 1),
            record("f/fast-busier", Some(2.0), 9, 4),
        ];
        records[4][HEALTH_FIELD] = json!({ "median_merge_hours": null, "merged_prs": 0 });
        sort_by_merge_speed(&mut records);
        let names: Vec<_> = records.iter().map(|r| repo_name(r).unwrap()).collect();
        assert_eq!(
            names,
            [
                "f/fast-busier",
                "d/fast-busier",
                "c/fast",
                "b/slow",
                "a/unknown",
                "e/no-median"
            ]
        );
        assert_eq!(requests_for(0), 0);
        assert_eq!(requests_for(20), 1);
        assert_eq!(requests_for(21), 2);
        assert_eq!(requests_for(100), 5);
    }

    /// Answers GraphQL queries from a script and records their bodies.
    struct Script {
        answers: Mutex<VecDeque<Value>>,
        posted: Arc<Mutex<Vec<Value>>>,
    }

    impl HttpTransport for Script {
        fn get(
            &self,
            _: &GetRequest,
            _: &Url,
            _: Duration,
        ) -> std::result::Result<HttpResponse, TransportError> {
            panic!("health makes no GET requests")
        }

        fn post_graphql(
            &self,
            request: &GraphQlRequest,
            _: &Url,
            _: Duration,
        ) -> std::result::Result<HttpResponse, TransportError> {
            assert_eq!(request.bearer_token, "fixture-token");
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            self.posted.lock().unwrap().push(body);
            let answer = self
                .answers
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected GitHub request");
            Ok(HttpResponse {
                status: 200,
                headers: HeaderMap::new(),
                body: serde_json::to_vec(&answer).unwrap(),
            })
        }
    }

    fn client(
        budget: u32,
        token: Option<&str>,
        answers: Vec<Value>,
    ) -> (HealthClient, Arc<Mutex<Vec<Value>>>) {
        let posted = Arc::new(Mutex::new(Vec::new()));
        let gateway = Gateway::with_transport(
            budget,
            HostPolicy::default(),
            Script {
                answers: Mutex::new(answers.into()),
                posted: Arc::clone(&posted),
            },
        )
        .unwrap();
        let client = HealthClient::with_token(Arc::new(gateway), TTL, token.map(str::to_owned));
        (client, posted)
    }

    fn repos(names: &[&str]) -> Vec<Option<String>> {
        names.iter().map(|name| Some((*name).to_owned())).collect()
    }

    fn answer(count: usize) -> Value {
        let data: Map<String, Value> = (0..count)
            .map(|slot| {
                let pr = merged(
                    "2026-12-10T00:00:00Z",
                    &format!("2026-12-10T{:02}:00:00Z", slot + 1),
                    user("someone"),
                );
                (format!("r{slot}"), node(vec![pr], vec![]))
            })
            .collect();
        json!({ "data": data })
    }

    #[test]
    fn health_is_fetched_in_batches_cached_for_the_ttl_and_read_offline() -> Result<()> {
        let store = Store::memory()?;
        let names = repos(&["Org/One", "org/two", "org/one", "bad name"]);
        let (github, posted) = client(5, Some("fixture-token"), vec![answer(2), answer(2)]);
        let batch = github.health(&store, &names, Freshness::Default, now())?;
        // One request for the two distinct repositories.
        let body = posted.lock().unwrap()[0].clone();
        assert_eq!(
            body["variables"],
            json!({"o0": "org", "n0": "one", "o1": "org", "n1": "two"})
        );
        assert!(body["query"]
            .as_str()
            .unwrap()
            .contains("r1:repository(owner:$o1,name:$n1)"));
        assert_eq!(
            batch.results[0].as_ref().unwrap().median_merge_hours,
            Some(1.0)
        );
        assert_eq!(
            batch.results[1].as_ref().unwrap().median_merge_hours,
            Some(2.0)
        );
        assert_eq!(batch.results[2], batch.results[0]);
        assert!(batch.results[3].is_none());
        // Only the unusable name is unknown.
        assert!(batch.partial);
        assert_eq!(
            batch.warnings,
            ["1 repositories have no usable GitHub name, so their health is unknown"]
        );
        assert_eq!(
            batch.check,
            HealthCheck {
                repos: 4,
                fetched: 2,
                unavailable: 1,
                requests: 1,
                batch_size: 20,
                authenticated: Some(true),
                ..HealthCheck::default()
            }
        );

        // Within the TTL the cache answers without a request.
        let names = repos(&["org/one", "org/two"]);
        let later = now() + TimeDelta::hours(11);
        let cached = github.health(&store, &names, Freshness::Default, later)?;
        assert_eq!(cached.results, batch.results[..2]);
        assert_eq!((cached.check.cached, cached.check.requests), (2, 0));
        assert_eq!(cached.check.authenticated, None);
        assert!(!cached.partial && cached.warnings.is_empty());

        // Offline past the TTL: the expired entries, with a warning.
        let expired = now() + TimeDelta::hours(13);
        let offline = github.health(&store, &names, Freshness::Offline, expired)?;
        assert_eq!(offline.results, batch.results[..2]);
        assert_eq!((offline.check.stale, offline.check.requests), (2, 0));
        assert!(!offline.partial);
        assert_eq!(
            offline.warnings,
            ["using stale repository health from 2026-12-16T12:00:00Z"]
        );
        // Offline with nothing cached: unknown and partial.
        let unknown = github.health(&store, &repos(&["org/three"]), Freshness::Offline, now())?;
        assert!(unknown.partial && unknown.results[0].is_none());
        assert_eq!(
            unknown.warnings,
            ["no cached health for 1 repositories in offline mode"]
        );

        // --fresh asks again even within the TTL.
        let fresh = github.health(&store, &names, Freshness::Fresh, later)?;
        assert_eq!((fresh.check.fetched, fresh.check.requests), (2, 1));
        assert_eq!(fresh.results[0].as_ref().unwrap().as_of, later);
        assert_eq!(posted.lock().unwrap().len(), 2);
        Ok(())
    }

    #[test]
    fn without_a_token_nothing_is_requested_and_the_cache_still_answers() -> Result<()> {
        let store = Store::memory()?;
        cache_health(
            &store,
            "org/old",
            Some(&sample("Rust", 3.0, 9, "2026-12-01T00:00:00Z")),
            now() - TimeDelta::days(2),
        )?;
        let (github, posted) = client(5, None, vec![]);
        let batch = github.health(
            &store,
            &repos(&["org/old", "org/new"]),
            Freshness::Default,
            now(),
        )?;
        assert!(posted.lock().unwrap().is_empty());
        assert_eq!(
            batch.results[0].as_ref().unwrap().median_merge_hours,
            Some(3.0)
        );
        assert!(batch.results[1].is_none());
        assert!(batch.partial);
        assert_eq!(batch.check.authenticated, Some(false));
        assert_eq!((batch.check.stale, batch.check.unavailable), (1, 1));
        assert_eq!(batch.warnings[0], NO_TOKEN);
        assert!(batch
            .warnings
            .contains(&"using stale repository health from 2026-12-14T12:00:00Z".to_owned()));
        assert!(batch
            .warnings
            .contains(&"health of 1 repositories is unknown".to_owned()));
        Ok(())
    }

    #[test]
    fn a_spent_budget_leaves_the_rest_unknown_and_missing_repositories_are_cached() -> Result<()> {
        let store = Store::memory()?;
        let names: Vec<String> = (0..BATCH_SIZE + 1).map(|n| format!("org/r{n}")).collect();
        let mut first = answer(BATCH_SIZE);
        // GitHub cannot find the first repository.
        first["data"]["r0"] = Value::Null;
        first["errors"] =
            json!([{ "type": "NOT_FOUND", "path": ["r0"], "message": "Could not resolve" }]);
        let (github, posted) = client(1, Some("fixture-token"), vec![first]);
        let names: Vec<Option<String>> = names.into_iter().map(Some).collect();
        let batch = github.health(&store, &names, Freshness::Default, now())?;
        assert_eq!(posted.lock().unwrap().len(), 1);
        assert!(batch.results[0].is_none());
        assert!(batch.results[1..BATCH_SIZE].iter().all(Option::is_some));
        assert!(batch.results[BATCH_SIZE].is_none());
        assert!(batch.partial);
        assert_eq!(batch.check.fetched, BATCH_SIZE as u64);
        assert_eq!(batch.check.unavailable, 2);
        assert_eq!(batch.warnings[0], BUDGET_WARNING);
        assert!(batch.warnings.contains(&"GitHub has no repository org/r0 (renamed, deleted, or private), so its health is unknown".to_owned()));

        // A missing repository is a cached answer, not partial, and costs
        // nothing on the next run.
        let (github, posted) = client(1, Some("fixture-token"), vec![]);
        let again = github.health(&store, &names[..1], Freshness::Default, now())?;
        assert!(posted.lock().unwrap().is_empty());
        assert!(again.results[0].is_none() && !again.partial);
        assert_eq!(again.check.cached, 1);
        Ok(())
    }

    #[test]
    fn a_failed_query_falls_back_to_the_cache_and_is_partial() -> Result<()> {
        let store = Store::memory()?;
        cache_health(
            &store,
            "org/a",
            Some(&sample("Go", 5.0, 9, "2026-12-01T00:00:00Z")),
            now() - TimeDelta::days(1),
        )?;
        let failure = json!({ "errors": [{ "message": "Something went wrong" }] });
        let (github, _) = client(5, Some("fixture-token"), vec![failure]);
        let batch = github.health(
            &store,
            &repos(&["org/a", "org/b"]),
            Freshness::Default,
            now(),
        )?;
        assert!(batch.results[0].is_some() && batch.results[1].is_none());
        assert!(batch.partial);
        assert_eq!(batch.check.requests, 1);
        assert_eq!(batch.check.stale, 1);
        // Once for the query, not once per repository in it.
        assert_eq!(
            batch
                .warnings
                .iter()
                .filter(|warning| *warning == "GitHub health query failed: Something went wrong")
                .count(),
            1,
            "{:?}",
            batch.warnings
        );
        Ok(())
    }
}
