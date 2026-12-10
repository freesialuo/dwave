//! Local aggregation over a whole matching issue set. Wave's `/issues` API has
//! no grouping, so rollups are computed from cached issue records.

use crate::filter::repo_name;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;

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
        let name = repo_name(issue)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(UNKNOWN_REPO);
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
            .saturating_add(weighted(&issue["points"], &issue["pointsMultiplier"]));
    }
    groups.sort_by(|left, right| {
        right
            .issues
            .cmp(&left.issues)
            .then_with(|| right.weighted_points.cmp(&left.weighted_points))
            .then_with(|| left.repo.to_lowercase().cmp(&right.repo.to_lowercase()))
            .then_with(|| left.repo.cmp(&right.repo))
    });
    groups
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

/// Points times the multiplier, rounded once after multiplying.
fn weighted(points: &Value, multiplier: &Value) -> u64 {
    let base = whole(points).unwrap_or(0);
    if multiplier.is_null() {
        return base;
    }
    if let (Some(points), Some(factor)) = (points.as_u64(), multiplier.as_u64()) {
        return points.saturating_mul(factor);
    }
    // A malformed multiplier keeps the base points.
    let Some(factor) = multiplier.as_f64().filter(|factor| factor.is_finite()) else {
        return base;
    };
    points
        .as_f64()
        .filter(|points| points.is_finite())
        .map_or(0, |points| {
            (points.max(0.0) * factor.max(0.0)).round() as u64
        })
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
