use anyhow::{ensure, Result};
use chrono::Utc;
use serde::Serialize;
use serde_json::json;
use wave_core::{
    applied::validate_login,
    config::{parse_duration, validate_slug},
    engine::{Freshness, IssueReference},
    github::{issue_reference, GhIssueStatus, GhPr, GitHubResult},
    rollup::weighted_points,
};

use crate::{
    args::WaveSelector,
    issue_id, links,
    render::{Report, View},
    usage, App,
};

impl App<'_> {
    pub(crate) fn snapshot(
        &mut self,
        program: &str,
        reference: &str,
        selector: WaveSelector,
        user: Option<&str>,
    ) -> Result<Report> {
        IssueReference::parse(reference).map_err(usage)?;
        if let Some(login) = user {
            validate_login(login).map_err(usage)?;
        }
        // Export only concise evidence warnings, without upstream error payloads.
        let mut schedule_partial = false;
        let selected = self.selected_wave(
            program,
            selector,
            true,
            &mut Vec::new(),
            &mut schedule_partial,
        )?;
        let wave = selected.applicant_window(self.now)?;
        let slug = selected.resolved.data["slug"]
            .as_str()
            .filter(|slug| validate_slug(slug).is_ok())
            .unwrap_or(program)
            .to_ascii_lowercase();
        let freshness = if selected.fallback.is_some() {
            Freshness::Offline
        } else {
            self.freshness
        };
        let mut issue = self.resolve_issue(program, reference, freshness)?;
        ensure!(
            issue.data["waveProgramId"].as_str() == Some(selected.program_id.as_str()),
            "the issue does not belong to Wave program {slug}"
        );
        links::attach_wave_links(&mut issue.data, &slug, Some(&selected.program_id));
        let github_ref =
            issue_reference(&issue.data).filter(|(repo, number)| valid_reference(repo, *number));
        let login = self
            .applied_client()?
            .login(&self.store, user, true, freshness, self.now)?;
        ensure!(
            validate_login(&login).is_ok(),
            "invalid GitHub viewer login"
        );
        // Wave and viewer resolution may have taken time. Date a fresh read
        // at its own start while retaining the original time for cache hits.
        let (github, budget_exhausted) = self
            .github()?
            .issue_for_wave(
                &self.store,
                github_ref.clone(),
                freshness,
                Utc::now(),
                wave,
                &login,
            )
            .unwrap_or_else(|_| {
                (
                    GitHubResult {
                        partial: true,
                        ..GitHubResult::default()
                    },
                    false,
                )
            });
        let observed_at = Utc::now();
        let status = github.observed();
        let history = status.and_then(|status| status.applicant_history(Some(wave)));
        let applicant_coverage = match history {
            Some(history) if history.truncated => Coverage::Truncated,
            Some(_) => Coverage::Complete,
            None => Coverage::Unknown,
        };
        let position = history.and_then(|found| {
            found
                .applicants
                .iter()
                .position(|applicant| applicant.eq_ignore_ascii_case(&login))
                .map(|index| index + 1)
        });
        let application_status = match (position, applicant_coverage) {
            (Some(_), _) => "visible",
            (None, Coverage::Complete) => "absent",
            (None, _) => "unknown",
        };
        let (pr_coverage, pr_links) = pull_requests(status);
        let github_issue_status = if status.is_some() {
            "visible"
        } else if github.missing && github_ref.is_some() {
            "unavailable"
        } else {
            "unknown"
        };
        let data = json!({
            "kind": "issue_snapshot",
            "observed_at": observed_at,
            "program": {"slug": slug, "id": selected.program_id},
            "wave": {"id": selected.wave["id"].as_str(), "number": wave.number,
                "since": wave.since, "until": wave.until},
            "issue": {
                "wave_id": issue_id(&issue.data)?,
                "repo": github_ref.as_ref().map(|(repo, _)| repo),
                "number": github_ref.as_ref().map(|(_, number)| number),
                "github_url": github_ref.as_ref().map(|(repo, number)| format!("https://github.com/{repo}/issues/{number}")),
                "wave_url": issue.data["wave_url"],
                "apply_url": issue.data["apply_url"],
                "wave_pr_url": issue.data["prLink"].as_str().and_then(|url| canonical_pr_url(&GhPr::new(url, "unknown", false, None))),
                "weighted_points": weighted_points(&issue.data),
            },
            "login": login,
            "wave_program_as_of": selected.resolved.as_of,
            "wave_schedule_as_of": selected.schedule_as_of,
            "wave_as_of": issue.as_of,
            "github_as_of": github.as_of,
            "github_issue_status": github_issue_status,
            "applicants": {"coverage": applicant_coverage, "visible_count": history.map(|found| found.count)},
            "application": {"status": application_status, "visible_position": position,
                "applied_at": position.and(github.selected_application_at)},
            "pull_requests": {"coverage": pr_coverage, "links": pr_links},
        });
        let mut report = Report::new(View::Fields, data, Some(observed_at)).program(&slug);
        let mut incomplete = |warning: &str| {
            report.meta.partial = true;
            report.meta.warnings.push(warning.into());
        };
        if schedule_partial {
            incomplete("the Wave program or wave schedule could not be refreshed; using cached schedule evidence");
        }
        if issue.partial || self.stale(issue.as_of, self.engine_config.issue_ttl) {
            incomplete("the Wave issue evidence is stale or could not be refreshed");
        }
        if budget_exhausted {
            incomplete(
                "request budget reached during the GitHub issue check; raise --max-requests",
            );
        } else if github.cached_fallback {
            incomplete("the GitHub refresh stopped; using cached evidence");
        } else if github.partial {
            incomplete(match github_issue_status {
                "unavailable" => "GitHub did not expose the issue",
                _ => "the GitHub issue check could not settle all evidence",
            });
        }
        if github.as_of.is_some()
            && self.stale(github.as_of, parse_duration(&self.config.github_ttl)?)
        {
            incomplete("the GitHub evidence is older than github_ttl");
        }
        match applicant_coverage {
            Coverage::Truncated => incomplete(
                "the visible applicant count is a lower bound because the history is incomplete",
            ),
            Coverage::Unknown => {
                incomplete("no usable GitHub applicant history covers the selected wave")
            }
            Coverage::Complete => {}
        }
        if pr_coverage != Coverage::Complete {
            incomplete("the GitHub pull request evidence is incomplete");
        }
        Ok(report)
    }

    fn stale(&self, as_of: Option<chrono::DateTime<Utc>>, ttl: std::time::Duration) -> bool {
        Freshness::Default.allows_fetch(as_of, ttl, self.now)
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Coverage {
    Complete,
    Truncated,
    Unknown,
}

#[derive(Serialize)]
struct PullRequest {
    url: String,
    state: &'static str,
    closes: Option<bool>,
}

fn pull_requests(status: Option<&GhIssueStatus>) -> (Coverage, Option<Vec<PullRequest>>) {
    let Some(status) = status else {
        return (Coverage::Unknown, None);
    };
    if let Some(prs) = &status.prs {
        let links: Vec<_> = prs.iter().filter_map(pull_request).collect();
        let coverage = if status.truncated || links.len() < prs.len() {
            Coverage::Truncated
        } else {
            Coverage::Complete
        };
        return (coverage, Some(links));
    }
    // Legacy statuses may know links without knowing their states or effect.
    let links: Vec<_> = status
        .linked_prs
        .iter()
        .filter_map(|url| pull_request(&GhPr::new(url, "unknown", false, None)))
        .collect();
    let coverage = if status.truncated {
        Coverage::Truncated
    } else {
        Coverage::Unknown
    };
    (coverage, (!links.is_empty()).then_some(links))
}

fn pull_request(pr: &GhPr) -> Option<PullRequest> {
    let url = canonical_pr_url(pr)?;
    let state = match pr.state.as_str() {
        "open" => "open",
        "closed" => "closed",
        "merged" => "merged",
        _ => "unknown",
    };
    Some(PullRequest {
        url,
        state,
        closes: pr.closes,
    })
}

fn canonical_pr_url(pr: &GhPr) -> Option<String> {
    let (repo, number) = pr
        .reference()
        .filter(|(repo, number)| valid_reference(repo, *number))?;
    Some(format!("https://github.com/{repo}/pull/{number}"))
}

fn valid_reference(repo: &str, number: u64) -> bool {
    matches!(IssueReference::parse(&format!("{repo}#{number}")),
        Ok(IssueReference::GitHub(parsed, n)) if parsed == repo && n == number)
}
