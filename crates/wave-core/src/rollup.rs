//! Local aggregation over a whole matching issue set. Wave's `/issues` API has
//! no grouping, so rollups are computed from cached issue records.

use crate::filter::{issue_time, repo_name, Sort};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use std::{cmp::Ordering, collections::HashMap};

/// Group name for issues whose record carries no repository name. Keeping
/// them (instead of skipping) makes the group totals add up to the listing.
pub const UNKNOWN_REPO: &str = "(unknown repository)";

/// Issue counts and points for one repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepoGroup {
    /// `repo.gitHubRepoFullName`, as accepted by `--repo`, or [`UNKNOWN_REPO`].
    pub repo: String,
    /// `repo.id`, when any grouped issue carried it.
    pub repo_id: Option<String>,
    pub issues: u64,
    /// Sum of `points`; a missing or null value counts as 0.
    pub points: u64,
    /// Sum of `points × pointsMultiplier`, rounded per issue; a missing or
    /// null multiplier counts as 1.
    pub weighted_points: u64,
}

/// Groups issues by repository name (case-insensitively, keeping the first
/// spelling seen), ordered by issue count, then weighted points, descending,
/// then by name.
pub fn group_by_repo(issues: &[Value]) -> Vec<RepoGroup> {
    let mut groups: Vec<RepoGroup> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for issue in issues {
        let name = group_name(issue);
        let slot = *index.entry(name.to_ascii_lowercase()).or_insert_with(|| {
            groups.push(RepoGroup {
                repo: name.to_owned(),
                repo_id: None,
                issues: 0,
                points: 0,
                weighted_points: 0,
            });
            groups.len() - 1
        });
        let group = &mut groups[slot];
        if group.repo_id.is_none() {
            group.repo_id = issue["repo"]["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
        }
        let points = whole(&issue["points"]).unwrap_or(0);
        group.issues += 1;
        group.points = group.points.saturating_add(points);
        group.weighted_points = group
            .weighted_points
            .saturating_add(weighted_points(issue).unwrap_or(0));
    }
    groups.sort_by(default_order);
    groups
}

/// Reorders groups built by [`group_by_repo`] from the same `issues` by an
/// explicit issue sort key, descending; ties keep the default order:
///
/// - [`Sort::Points`]: total points, then weighted points, then issue count;
/// - [`Sort::Weighted`]: total weighted points, then issue count and name;
/// - [`Sort::Updated`] / [`Sort::Created`]: the newest `updatedAt` /
///   `createdAt` among the group's issues (groups without one sort last).
pub fn sort_groups(groups: &mut [RepoGroup], issues: &[Value], sort: Sort) {
    match sort {
        Sort::Weighted => groups.sort_by(|left, right| {
            right
                .weighted_points
                .cmp(&left.weighted_points)
                .then_with(|| default_order(left, right))
        }),
        Sort::Points => groups.sort_by(|left, right| {
            right
                .points
                .cmp(&left.points)
                .then_with(|| right.weighted_points.cmp(&left.weighted_points))
                .then_with(|| default_order(left, right))
        }),
        Sort::Updated | Sort::Created => {
            let field = if sort == Sort::Updated {
                "updatedAt"
            } else {
                "createdAt"
            };
            let mut newest: HashMap<String, DateTime<Utc>> = HashMap::new();
            for issue in issues {
                if let Some(time) = issue_time(issue, field) {
                    newest
                        .entry(group_name(issue).to_ascii_lowercase())
                        .and_modify(|seen| *seen = (*seen).max(time))
                        .or_insert(time);
                }
            }
            let newest = |group: &RepoGroup| newest.get(&group.repo.to_ascii_lowercase()).copied();
            // `None < Some`, so comparing right to left puts None last.
            groups.sort_by(|left, right| {
                newest(right)
                    .cmp(&newest(left))
                    .then_with(|| default_order(left, right))
            });
        }
    }
}

/// The group an issue belongs to: its trimmed repository name, or
/// [`UNKNOWN_REPO`]. Groups are keyed by its ASCII lowercase form.
fn group_name(issue: &Value) -> &str {
    repo_name(issue)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(UNKNOWN_REPO)
}

/// Issue count, then weighted points, descending, then name.
fn default_order(left: &RepoGroup, right: &RepoGroup) -> Ordering {
    right
        .issues
        .cmp(&left.issues)
        .then_with(|| right.weighted_points.cmp(&left.weighted_points))
        .then_with(|| left.repo.to_lowercase().cmp(&right.repo.to_lowercase()))
        .then_with(|| left.repo.cmp(&right.repo))
}

/// A non-negative JSON number, rounded to the nearest integer.
fn whole(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|number| number.is_finite())
            .map(|number| number.max(0.0).round() as u64)
    })
}

/// An issue's contribution to a repository's weighted total, rounded once
/// after multiplication. Unknown points sort last and contribute zero.
pub fn weighted_points(issue: &Value) -> Option<u64> {
    let points = &issue["points"];
    let multiplier = &issue["pointsMultiplier"];
    if let (Some(points), Some(factor)) = (points.as_u64(), multiplier.as_u64()) {
        return Some(points.saturating_mul(factor));
    }
    // An absent or malformed multiplier keeps the base points.
    let Some(factor) = multiplier.as_f64().filter(|factor| factor.is_finite()) else {
        return whole(points);
    };
    points
        .as_f64()
        .filter(|points| points.is_finite())
        .map(|points| (points.max(0.0) * factor.max(0.0)).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn issue(repo: Option<&str>, points: Value, multiplier: Option<Value>) -> Value {
        let mut issue = json!({ "points": points });
        if let Some(repo) = repo {
            issue["repo"] = json!({ "gitHubRepoFullName": repo, "id": format!("{repo}-id") });
        }
        if let Some(multiplier) = multiplier {
            issue["pointsMultiplier"] = multiplier;
        }
        issue
    }

    #[test]
    fn weights_points_by_integer_float_and_missing_multipliers() {
        let groups = group_by_repo(&[
            issue(Some("a/one"), json!(100), None),
            issue(Some("a/one"), json!(100), Some(json!(1))),
            issue(Some("a/one"), json!(100), Some(json!(2))),
            issue(Some("a/one"), json!(100), Some(json!(1.5))),
            issue(Some("a/one"), json!(25), Some(json!(1.25))),
            issue(Some("a/one"), json!(10), Some(Value::Null)),
            issue(Some("a/one"), json!(10), Some(json!("bogus"))),
        ]);
        assert_eq!(
            groups,
            [RepoGroup {
                repo: "a/one".into(),
                repo_id: Some("a/one-id".into()),
                issues: 7,
                points: 445,
                // 100 + 100 + 200 + 150 + round(31.25) + 10 + 10
                weighted_points: 601,
            }]
        );
    }

    #[test]
    fn null_or_missing_points_count_the_issue_with_zero_points() {
        let mut missing = issue(Some("a/one"), Value::Null, Some(json!(3)));
        missing.as_object_mut().unwrap().remove("points");
        let groups = group_by_repo(&[
            issue(Some("a/one"), Value::Null, Some(json!(2))),
            missing,
            issue(Some("a/one"), json!(7.6), None),
        ]);
        assert_eq!(groups[0].issues, 3);
        assert_eq!(groups[0].points, 8);
        assert_eq!(groups[0].weighted_points, 8);
    }

    #[test]
    fn rounds_fractional_points_once_after_the_multiplier() {
        let groups = group_by_repo(&[
            issue(Some("a/one"), json!(7.6), Some(json!(2))),
            issue(Some("a/one"), json!(7.6), Some(json!(1.5))),
        ]);
        // round(7.6 × 2) = 15 and round(7.6 × 1.5) = 11, not 8 × 2 + 8 × 1.5.
        assert_eq!(groups[0].points, 16);
        assert_eq!(groups[0].weighted_points, 26);
    }

    #[test]
    fn orders_by_issues_then_weighted_points_then_name() {
        let groups = group_by_repo(&[
            issue(Some("z/low"), json!(10), None),
            issue(Some("b/tie"), json!(50), None),
            issue(Some("a/tie"), json!(50), None),
            issue(Some("m/heavy"), json!(10), Some(json!(10))),
            issue(Some("many/issues"), json!(1), None),
            issue(Some("Many/Issues"), json!(1), None),
        ]);
        let names: Vec<_> = groups.iter().map(|group| group.repo.as_str()).collect();
        assert_eq!(names, ["many/issues", "m/heavy", "a/tie", "b/tie", "z/low"]);
        assert_eq!(groups[0].issues, 2);
    }

    fn dated(repo: &str, points: u64, updated: &str, created: &str) -> Value {
        let mut issue = issue(Some(repo), json!(points), None);
        issue["updatedAt"] = json!(updated);
        issue["createdAt"] = json!(created);
        issue
    }

    fn sorted(issues: &[Value], sort: Sort) -> Vec<String> {
        let mut groups = group_by_repo(issues);
        sort_groups(&mut groups, issues, sort);
        groups.into_iter().map(|group| group.repo).collect()
    }

    const OLD: &str = "2026-01-01T00:00:00Z";
    const MID: &str = "2026-02-01T00:00:00Z";
    const NEW: &str = "2026-03-01T00:00:00Z";

    #[test]
    fn points_sort_orders_groups_by_points_then_weighted_then_issues_then_name() {
        let mut heavy = issue(Some("w/heavy"), json!(100), Some(json!(3)));
        heavy["updatedAt"] = json!(OLD);
        let issues = [
            dated("many/small", 40, OLD, OLD),
            dated("many/small", 40, OLD, OLD),
            dated("many/small", 40, OLD, OLD),
            dated("one/big", 500, OLD, OLD),
            heavy,
            dated("b/plain", 100, OLD, OLD),
            dated("a/split", 50, OLD, OLD),
            dated("a/split", 50, OLD, OLD),
            dated("a/plain", 100, OLD, OLD),
        ];
        // Default order is by issue count first.
        assert_eq!(
            group_by_repo(&issues)
                .into_iter()
                .map(|group| group.repo)
                .collect::<Vec<_>>(),
            [
                "many/small",
                "a/split",
                "one/big",
                "w/heavy",
                "a/plain",
                "b/plain"
            ]
        );
        // 500, then 120, then four groups with 100 points: weighted 300 first,
        // then two issues before one, then by name.
        assert_eq!(
            sorted(&issues, Sort::Points),
            [
                "one/big",
                "many/small",
                "w/heavy",
                "a/split",
                "a/plain",
                "b/plain"
            ]
        );
    }

    #[test]
    fn weighted_groups_break_ties_by_issue_count_then_name() {
        let rows = [
            issue(Some("z/two"), json!(1), Some(json!(2))),
            issue(Some("z/two"), json!(2), None),
            issue(Some("b/one"), json!(1), Some(json!(4))),
            issue(Some("a/one"), json!(4), None),
        ];
        assert_eq!(sorted(&rows, Sort::Weighted), ["z/two", "a/one", "b/one"]);
    }

    #[test]
    fn updated_and_created_sorts_order_groups_by_their_newest_issue() {
        let mut undated = issue(Some("no/dates"), json!(900), None);
        undated["updatedAt"] = json!("not a timestamp");
        let issues = [
            dated("busy/repo", 10, OLD, NEW),
            dated("busy/repo", 10, OLD, OLD),
            dated("Fresh/Repo", 10, OLD, OLD),
            dated("fresh/repo", 10, NEW, OLD),
            dated("mid/b", 10, MID, MID),
            dated("mid/a", 10, MID, MID),
            undated,
        ];
        assert_eq!(
            sorted(&issues, Sort::Updated),
            // Ties on the newest time keep the default order (count, then name).
            ["Fresh/Repo", "mid/a", "mid/b", "busy/repo", "no/dates"]
        );
        assert_eq!(
            sorted(&issues, Sort::Created),
            ["busy/repo", "mid/a", "mid/b", "Fresh/Repo", "no/dates"]
        );
    }

    #[test]
    fn issues_without_a_repository_share_a_placeholder_group() {
        let mut blank = issue(Some(" "), json!(5), None);
        blank["repo"]["id"] = Value::Null;
        let groups = group_by_repo(&[issue(None, json!(5), None), blank]);
        assert_eq!(
            groups,
            [RepoGroup {
                repo: UNKNOWN_REPO.into(),
                repo_id: None,
                issues: 2,
                points: 10,
                weighted_points: 10,
            }]
        );
        assert!(group_by_repo(&[]).is_empty());
    }
}
