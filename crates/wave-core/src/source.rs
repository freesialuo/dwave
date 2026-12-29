//! Read-only Wave endpoint adapter and wire records.

use crate::gateway::{Gateway, GetRequest};
use anyhow::{bail, ensure, Context, Result};
use reqwest::Url;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

pub use crate::gateway::BudgetExhausted;

pub const WAVE_API: &str = "https://wave-api.drips.network";
pub const PAGE_LIMIT: u32 = 100;

/// Wave's undocumented JSON is retained verbatim, including unknown fields and enum values.
pub type Issue = Value;
pub type Program = Value;
pub type Wave = Value;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteQuery {
    pub program_id: String,
    pub state: Option<String>,
    pub has_applications: Option<bool>,
    pub has_pr: Option<bool>,
    /// Wave's own `assignedApplicant` predicate (`applicantAssigned`). It
    /// ignores GitHub assignees, so the remote set is a superset of the local
    /// `assigned` filter. Omitted when unset so existing scope keys stay valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_applicant: Option<bool>,
    pub search: Option<String>,
    pub repo_id: Option<String>,
    pub sort_by: Option<String>,
    pub sort_order: Option<String>,
    pub limit: u32,
}

impl RemoteQuery {
    pub(crate) fn covers(&self, requested: &Self) -> bool {
        self.program_id == requested.program_id
            && (self.state.is_none() || self.state == requested.state)
            && (self.has_pr.is_none() || self.has_pr == requested.has_pr)
            && (self.assigned_applicant.is_none()
                || self.assigned_applicant == requested.assigned_applicant)
            && (self.search.is_none() || self.search == requested.search)
            && (self.repo_id.is_none() || self.repo_id == requested.repo_id)
            // The remote predicate supplies application history when the row
            // only carries a pending count.
            && self.has_applications == requested.has_applications
    }
}

/// Sort keys accepted by Wave's repository listing. Wave always sorts descending.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoSort {
    #[default]
    Issues,
    Stars,
    Forks,
}

impl RepoSort {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Issues => "issueCount",
            Self::Stars => "stargazersCount",
            Self::Forks => "forksCount",
        }
    }

    /// The sort value of a program-repository record.
    pub fn value(self, record: &Value) -> Option<u64> {
        match self {
            Self::Issues => record["issueCount"].as_u64(),
            Self::Stars => record["repo"]["stargazersCount"].as_u64(),
            Self::Forks => record["repo"]["forksCount"].as_u64(),
        }
    }
}

/// Query for `GET /api/wave-programs/{id}/repos`, which paginates by page number.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoQuery {
    /// Wave's fuzzy match over repository names and descriptions.
    pub search: Option<String>,
    /// Primary languages; Wave matches any of them.
    pub languages: Vec<String>,
    /// `None` leaves the order to Wave.
    pub sort: Option<RepoSort>,
    pub limit: u32,
    /// One-based page number.
    pub page: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page<T> {
    pub data: Vec<T>,
    pub total: Option<u64>,
    pub next_cursor: Option<String>,
}

pub trait WaveSource {
    fn program(&self, slug: &str) -> Result<Program>;
    fn waves(&self, program_id: &str, limit: u32) -> Result<Vec<Wave>>;
    /// One schedule page. Sources exposing an already complete in-memory schedule
    /// can keep implementing only `waves`.
    fn waves_page(&self, program_id: &str, limit: u32, page: u32) -> Result<Page<Wave>> {
        ensure!(page == 1, "this Wave source has no more schedule pages");
        Ok(Page {
            data: self.waves(program_id, limit)?,
            total: None,
            next_cursor: None,
        })
    }
    fn issues_page(&self, query: &RemoteQuery, cursor: Option<&str>) -> Result<Page<Issue>>;
    fn issue(&self, id: &str) -> Result<Option<Issue>>;

    /// List repositories enrolled in a program. Records keep Wave's JSON; the
    /// page's `next_cursor` holds the next page number when there is one.
    fn program_repos(&self, _program_id: &str, _query: &RepoQuery) -> Result<Page<Value>> {
        bail!("this Wave source cannot list program repositories")
    }

    /// Resolve the public issue title for a cold GitHub reference lookup.
    fn github_issue_title(&self, _repo: &str, _number: u64) -> Result<Option<String>> {
        Ok(None)
    }

    fn remaining_requests(&self) -> Option<u64> {
        None
    }

    /// Allow `extra` more requests than the source's own cap, if it has one,
    /// unless that would take the cap past `ceiling` requests in all. `false`
    /// when the cap was left as it was.
    fn extend_budget(&self, _extra: u64, _ceiling: u64) -> bool {
        true
    }
}

pub struct HttpWaveSource {
    gateway: Arc<Gateway>,
    base_url: Url,
}

impl HttpWaveSource {
    pub fn new(gateway: Arc<Gateway>) -> Self {
        Self {
            gateway,
            base_url: Url::parse(WAVE_API).expect("valid Wave API URL"),
        }
    }

    pub fn with_base_url(gateway: Arc<Gateway>, base_url: &str) -> Result<Self> {
        let base_url = Url::parse(base_url).context("invalid Wave API base URL")?;
        ensure!(
            matches!(base_url.scheme(), "http" | "https")
                && base_url.has_host()
                && base_url.username().is_empty()
                && base_url.password().is_none()
                && base_url.query().is_none()
                && base_url.fragment().is_none(),
            "Wave API base must be an HTTP(S) URL without credentials, a query, or a fragment"
        );
        Ok(Self { gateway, base_url })
    }

    fn endpoint(&self, parts: &[&str]) -> Url {
        let mut url = self.base_url.clone();
        url.path_segments_mut()
            .expect("HTTP URL supports path segments")
            .pop_if_empty()
            .push("api")
            .extend(parts);
        url
    }

    fn get<T: DeserializeOwned>(&self, url: Url) -> Result<Option<T>> {
        let response = self.gateway.get_json(GetRequest::new(url.as_str()))?;
        match response.status {
            404 => Ok(None),
            304 => bail!("unexpected HTTP 304 from Wave API"),
            _ => Ok(response.body),
        }
    }
}

impl WaveSource for HttpWaveSource {
    fn program(&self, slug: &str) -> Result<Program> {
        validate_segment(slug)?;
        let program: Program = self
            .get(self.endpoint(&["wave-programs", slug]))?
            .with_context(|| format!("Wave program {slug} was not found"))?;
        ensure_record(&program, "program")?;
        Ok(program)
    }

    fn waves(&self, program_id: &str, limit: u32) -> Result<Vec<Wave>> {
        Ok(self.waves_page(program_id, limit, 1)?.data)
    }

    fn waves_page(&self, program_id: &str, limit: u32, page: u32) -> Result<Page<Wave>> {
        validate_segment(program_id)?;
        ensure!(page > 0, "schedule page must be positive");
        let limit = limit.clamp(1, PAGE_LIMIT);
        let mut url = self.endpoint(&["wave-programs", program_id, "waves"]);
        url.query_pairs_mut()
            .append_pair("limit", &limit.to_string());
        if page != 1 {
            url.query_pairs_mut().append_pair("page", &page.to_string());
        }
        let result: WirePage<Wave> = self.get(url)?.context("Wave listing was not found")?;
        for wave in &result.data {
            ensure_record(wave, "wave")?;
        }
        // The older unpaginated endpoint returns only a data array.
        let total = result
            .pagination
            .as_ref()
            .and_then(|pagination| pagination.total);
        let more = result.pagination.is_some_and(|pagination| {
            pagination
                .has_next_page
                .or_else(|| total.map(|total| u64::from(page) * u64::from(limit) < total))
                .unwrap_or(false)
        });
        let next = if more {
            Some(
                page.checked_add(1)
                    .context("Wave schedule page overflow")?
                    .to_string(),
            )
        } else {
            None
        };
        Ok(Page {
            data: result.data,
            total,
            next_cursor: next,
        })
    }

    fn issues_page(&self, query: &RemoteQuery, cursor: Option<&str>) -> Result<Page<Issue>> {
        ensure!(
            !query.program_id.trim().is_empty(),
            "Wave program ID is required"
        );
        let mut url = self.endpoint(&["issues"]);
        let has_applications = query.has_applications.map(|value| value.to_string());
        let has_pr = query.has_pr.map(|value| value.to_string());
        let assigned_applicant = query.assigned_applicant.map(|value| value.to_string());
        {
            let mut query_pairs = url.query_pairs_mut();
            query_pairs
                .append_pair("waveProgramId", &query.program_id)
                .append_pair("limit", &query.limit.clamp(1, PAGE_LIMIT).to_string());
            for (key, value) in [
                ("state", query.state.as_deref()),
                ("hasApplications", has_applications.as_deref()),
                ("hasPr", has_pr.as_deref()),
                ("applicantAssigned", assigned_applicant.as_deref()),
                ("search", query.search.as_deref()),
                ("repoId", query.repo_id.as_deref()),
                ("sortBy", query.sort_by.as_deref()),
                ("sortOrder", query.sort_order.as_deref()),
                ("cursor", cursor),
            ] {
                if let Some(value) = value {
                    query_pairs.append_pair(key, value);
                }
            }
        }

        let result: WirePage<Issue> = self.get(url)?.context("Wave issue listing was not found")?;
        for issue in &result.data {
            ensure_record(issue, "issue")?;
        }
        let pagination = result
            .pagination
            .context("Wave issue listing omitted pagination")?;
        let cursor = pagination
            .next_cursor
            .filter(|cursor| !cursor.trim().is_empty());
        let next_cursor = match (pagination.has_next_page, cursor) {
            (Some(false), _) => None,
            (_, Some(cursor)) => Some(cursor),
            (Some(true), None) => {
                bail!("Wave pagination indicates another page but omitted its cursor")
            }
            (None, None) => bail!("Wave issue pagination omitted completion metadata"),
        };
        Ok(Page {
            data: result.data,
            total: pagination.total,
            next_cursor,
        })
    }

    fn issue(&self, id: &str) -> Result<Option<Issue>> {
        validate_segment(id)?;
        let issue: Option<Issue> = self.get(self.endpoint(&["issues", id]))?;
        if let Some(issue) = &issue {
            let actual = ensure_record(issue, "issue")?;
            ensure!(
                actual.eq_ignore_ascii_case(id),
                "Wave returned an unexpected issue ID"
            );
        }
        Ok(issue)
    }

    fn program_repos(&self, program_id: &str, query: &RepoQuery) -> Result<Page<Value>> {
        validate_segment(program_id)?;
        let page = query.page.max(1);
        let mut url = self.endpoint(&["wave-programs", program_id, "repos"]);
        {
            let mut query_pairs = url.query_pairs_mut();
            query_pairs
                .append_pair("limit", &query.limit.clamp(1, PAGE_LIMIT).to_string())
                .append_pair("page", &page.to_string());
            if let Some(search) = query.search.as_deref() {
                query_pairs.append_pair("search", search);
            }
            if !query.languages.is_empty() {
                query_pairs.append_pair("primaryLanguages", &query.languages.join(","));
            }
            if let Some(sort) = query.sort {
                query_pairs.append_pair("sortBy", sort.wire());
            }
        }

        let result: WirePage<Value> = self
            .get(url)?
            .context("Wave repository listing was not found")?;
        for record in &result.data {
            ensure_record(record, "repository")?;
        }
        let pagination = result
            .pagination
            .context("Wave repository listing omitted pagination")?;
        let next_cursor = match pagination.has_next_page {
            Some(true) => Some((page + 1).to_string()),
            Some(false) => None,
            None => bail!("Wave repository pagination omitted completion metadata"),
        };
        Ok(Page {
            data: result.data,
            total: pagination.total,
            next_cursor,
        })
    }

    fn github_issue_title(&self, repo: &str, number: u64) -> Result<Option<String>> {
        let (owner, name) = repo
            .split_once('/')
            .context("expected a GitHub owner/repo")?;
        validate_segment(owner)?;
        validate_segment(name)?;
        ensure!(
            !name.contains('/') && number > 0,
            "invalid GitHub issue reference"
        );

        let mut url = Url::parse("https://api.github.com").expect("valid GitHub API URL");
        url.path_segments_mut()
            .expect("HTTPS URL supports path segments")
            .pop_if_empty()
            .extend(["repos", owner, name, "issues", &number.to_string()]);
        let mut request = GetRequest::new(url.as_str());
        request.accept = Some("application/vnd.github+json".to_owned());
        let fetched = self.gateway.get_json::<GitHubIssue>(request)?;
        ensure!(fetched.status != 304, "unexpected HTTP 304 from GitHub");
        Ok(fetched.body.and_then(|record| {
            record
                .pull_request
                .is_none()
                .then_some(record.title)
                .flatten()
        }))
    }

    fn remaining_requests(&self) -> Option<u64> {
        Some(self.gateway.remaining().into())
    }

    fn extend_budget(&self, extra: u64, ceiling: u64) -> bool {
        self.gateway.extend_cap(
            u32::try_from(extra).unwrap_or(u32::MAX),
            u32::try_from(ceiling).unwrap_or(u32::MAX),
        )
    }
}

#[derive(Deserialize)]
struct GitHubIssue {
    title: Option<String>,
    pull_request: Option<Value>,
}

#[derive(Deserialize)]
struct WirePage<T> {
    data: Vec<T>,
    pagination: Option<WirePagination>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WirePagination {
    total: Option<u64>,
    has_next_page: Option<bool>,
    next_cursor: Option<String>,
}

fn ensure_record<'a>(record: &'a Value, kind: &str) -> Result<&'a str> {
    record
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .with_context(|| format!("Wave {kind} omitted its ID"))
}

fn validate_segment(segment: &str) -> Result<()> {
    ensure!(
        !segment.trim().is_empty() && !matches!(segment, "." | ".."),
        "invalid Wave endpoint identifier"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::RemoteQuery;

    fn open_query() -> RemoteQuery {
        RemoteQuery {
            program_id: "program".into(),
            state: Some("open".into()),
            sort_by: Some("updatedAt".into()),
            sort_order: Some("desc".into()),
            limit: 100,
            ..RemoteQuery::default()
        }
    }

    #[test]
    fn unset_assigned_applicant_keeps_existing_scope_keys() {
        // Scope keys persisted before `assigned_applicant` existed.
        let key = r#"{"program_id":"program","state":"open","has_applications":null,"has_pr":null,"search":null,"repo_id":null,"sort_by":"updatedAt","sort_order":"desc","limit":100}"#;
        assert_eq!(serde_json::to_string(&open_query()).unwrap(), key);
        assert_eq!(
            serde_json::from_str::<RemoteQuery>(key).unwrap(),
            open_query()
        );
        let unassigned = RemoteQuery {
            assigned_applicant: Some(false),
            ..open_query()
        };
        assert!(serde_json::to_string(&unassigned)
            .unwrap()
            .contains(r#""has_pr":null,"assigned_applicant":false,"search""#));
    }

    #[test]
    fn legacy_keyword_cache_cannot_cover_a_title_search() {
        use crate::filter::{Filter, Sort};

        // The old completed listing may have zero matches for a repo where
        // the issue endpoint nevertheless returns titles such as ProposalCard.
        let old = RemoteQuery {
            search: Some("card".into()),
            ..open_query()
        };
        let filter = Filter {
            search: old.search.clone(),
            ..Filter::default()
        };
        for forced_scope in [false, true] {
            let plan = filter.plan("program".into(), None, Sort::Updated, forced_scope);
            assert_ne!(old, plan.remote);
            assert!(!old.covers(&plan.remote));
        }
    }

    #[test]
    fn assigned_applicant_scopes_cover_only_matching_requests() {
        let any = open_query();
        let unassigned = RemoteQuery {
            assigned_applicant: Some(false),
            ..open_query()
        };
        let assigned = RemoteQuery {
            assigned_applicant: Some(true),
            ..open_query()
        };
        assert!(any.covers(&any));
        assert!(any.covers(&unassigned));
        assert!(any.covers(&assigned));
        assert!(unassigned.covers(&unassigned));
        assert!(!unassigned.covers(&any));
        assert!(!unassigned.covers(&assigned));
    }
}
