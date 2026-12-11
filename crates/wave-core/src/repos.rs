//! Ordering and availability for program-repository records. Wave's
//! repository listing pins some repositories ahead of its `sortBy` key, and
//! its `issueCount` includes issues that are already taken, so `dwave repos`
//! sorts the whole catalogue locally and joins the cached per-repository
//! rollup of available issues.

use crate::filter::{repo_name, Filter};
use crate::rollup::{group_by_repo, RepoGroup};
use crate::source::RepoSort;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::HashMap;

/// The one field `dwave repos` adds to each Wave program-repository record:
/// `{issues, points, weighted_points, as_of}` for the repository's available
/// issues, or `null` while no complete available-issue scope is cached.
pub const AVAILABLE_FIELD: &str = "dwave_available";

/// Sort keys for the repository catalogue, all descending.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RepoOrder {
    /// Wave's `issueCount`: every open issue, taken or not.
    #[default]
    Issues,
    Stars,
    Forks,
    /// Number of available issues.
    Available,
    /// Weighted points of the available issues.
    Weighted,
}

impl RepoOrder {
    /// Whether the order ranks by the available-issue rollup.
    pub fn needs_availability(self) -> bool {
        matches!(self, Self::Available | Self::Weighted)
    }
}

/// Issues a contributor can still take: open, unassigned, and without a PR.
/// This is the built-in `unassigned` preset, which a config can hide or
/// replace; availability always means this filter.
pub fn available_filter() -> Filter {
    Filter {
        assigned: Some(false),
        has_pr: Some(false),
        ..Filter::default()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counts {
    issues: u64,
    points: u64,
    weighted_points: u64,
}

impl Counts {
    fn add(&mut self, other: Self) {
        self.issues = self.issues.saturating_add(other.issues);
        self.points = self.points.saturating_add(other.points);
        self.weighted_points = self.weighted_points.saturating_add(other.weighted_points);
    }
}

/// A complete available-issue rollup, indexed for joining onto repository
/// records by `repo.id`, or by case-insensitive name when either side has no
/// UUID.
pub(crate) struct Availability {
    by_id: HashMap<String, Counts>,
    /// Groups whose issues carried no repository UUID.
    without_id: HashMap<String, Counts>,
    by_name: HashMap<String, Counts>,
    as_of: DateTime<Utc>,
}

impl Availability {
    /// Indexes available issues by their own repository UUID, and by name
    /// only those without one, so issues of distinct repositories never merge
    /// under a shared or missing name.
    pub(crate) fn from_issues(issues: &[Value], as_of: DateTime<Utc>) -> Self {
        // One group per issue keeps that issue's own UUID.
        let groups: Vec<RepoGroup> = issues
            .iter()
            .flat_map(|issue| group_by_repo(std::slice::from_ref(issue)))
            .collect();
        Self::new(&groups, as_of)
    }

    pub(crate) fn new(groups: &[RepoGroup], as_of: DateTime<Utc>) -> Self {
        let mut index = Self {
            by_id: HashMap::new(),
            without_id: HashMap::new(),
            by_name: HashMap::new(),
            as_of,
        };
        for group in groups {
            let counts = Counts {
                issues: group.issues,
                points: group.points,
                weighted_points: group.weighted_points,
            };
            let name = group.repo.to_ascii_lowercase();
            match &group.repo_id {
                // A renamed repository keeps its UUID across two name groups.
                Some(id) => index.by_id.entry(id.clone()).or_default().add(counts),
                None => index
                    .without_id
                    .entry(name.clone())
                    .or_default()
                    .add(counts),
            }
            index.by_name.entry(name).or_default().add(counts);
        }
        index
    }

    /// A repository without a matching group has no available issues.
    fn counts(&self, record: &Value) -> Counts {
        let name = repo_name(record).map(|name| name.trim().to_ascii_lowercase());
        let named = |index: &HashMap<String, Counts>| {
            name.as_ref()
                .and_then(|name| index.get(name))
                .copied()
                .unwrap_or_default()
        };
        match record["repo"]["id"].as_str().filter(|id| !id.is_empty()) {
            Some(id) => {
                let mut counts = self.by_id.get(id).copied().unwrap_or_default();
                counts.add(named(&self.without_id));
                counts
            }
            None => named(&self.by_name),
        }
    }

    /// Sets [`AVAILABLE_FIELD`] on every record; `null` without a rollup.
    pub(crate) fn annotate(rollup: Option<&Self>, records: &mut [Value]) {
        for record in records {
            let value = rollup.map_or(Value::Null, |rollup| {
                let counts = rollup.counts(record);
                json!({
                    "issues": counts.issues,
                    "points": counts.points,
                    "weighted_points": counts.weighted_points,
                    "as_of": rollup.as_of,
                })
            });
            if let Some(fields) = record.as_object_mut() {
                fields.insert(AVAILABLE_FIELD.into(), value);
            }
        }
    }
}

/// Orders annotated records by `order`, descending, with unknown values last.
/// Ties fall back to Wave's issue count, then the name, so the order is the
/// same on every run and page boundaries never overlap.
pub(crate) fn sort(records: &mut [Value], order: RepoOrder) {
    records.sort_by_cached_key(|record| {
        let available = |field: &str| record[AVAILABLE_FIELD][field].as_u64();
        let (primary, secondary) = match order {
            RepoOrder::Issues => (RepoSort::Issues.value(record), None),
            RepoOrder::Stars => (RepoSort::Stars.value(record), None),
            RepoOrder::Forks => (RepoSort::Forks.value(record), None),
            RepoOrder::Available => (available("issues"), available("weighted_points")),
            RepoOrder::Weighted => (available("weighted_points"), available("issues")),
        };
        (Reverse(primary), Reverse(secondary), tie_break(record))
    });
}

/// Orders the matches of a search by how closely the repository name
/// (`owner/name`) matches it, case-insensitively, best first: the full name,
/// then the bare name equal to the search; either starting with it; the full
/// name containing every whitespace-separated term; then the rest, which
/// Wave matched loosely or by description. Ties fall back as in [`sort`].
pub(crate) fn sort_by_name_match(records: &mut [Value], search: &str) {
    let query = search.trim().to_lowercase();
    let terms: Vec<&str> = query.split_whitespace().collect();
    records.sort_by_cached_key(|record| {
        let full = repo_name(record).unwrap_or_default().to_lowercase();
        let bare = full
            .rsplit_once('/')
            .map_or(full.as_str(), |(_, bare)| bare);
        let tier: u8 = if full == query {
            0
        } else if bare == query {
            1
        } else if full.starts_with(&query) || bare.starts_with(&query) {
            2
        } else if !terms.is_empty() && terms.iter().all(|term| full.contains(term)) {
            3
        } else {
            4
        };
        (tier, tie_break(record))
    });
}

/// Wave's issue count, then the name and record ID, so an order is the same
/// on every run and page boundaries never overlap.
fn tie_break(record: &Value) -> (Reverse<Option<u64>>, String, String, String) {
    let name = repo_name(record).unwrap_or_default();
    (
        Reverse(RepoSort::Issues.value(record)),
        name.to_lowercase(),
        name.to_owned(),
        record["id"].as_str().unwrap_or_default().to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn record(name: &str, id: Option<&str>, issues: u64, stars: u64) -> Value {
        json!({
            "id": format!("program-repo-{name}"),
            "issueCount": issues,
            "repo": { "id": id, "gitHubRepoFullName": name, "stargazersCount": stars },
        })
    }

    fn group(name: &str, id: Option<&str>, issues: u64, weighted: u64) -> RepoGroup {
        RepoGroup {
            repo: name.into(),
            repo_id: id.map(str::to_owned),
            issues,
            points: weighted / 2,
            weighted_points: weighted,
        }
    }

    fn names(records: &[Value]) -> Vec<&str> {
        records
            .iter()
            .map(|record| repo_name(record).unwrap())
            .collect()
    }

    #[test]
    fn availability_is_the_builtin_unassigned_preset() {
        let preset = Config::default().preset("unassigned").unwrap();
        assert_eq!(preset.filter, available_filter());
    }

    #[test]
    fn joins_by_repository_id_and_falls_back_to_the_name() {
        let as_of = Utc::now();
        let rollup = Availability::new(
            &[
                group("old/name", Some("renamed-id"), 2, 400),
                group("new/name", Some("renamed-id"), 1, 100),
                group("No/Uuid", None, 3, 60),
                group("same/name", Some("other-id"), 9, 900),
            ],
            as_of,
        );
        let mut records = vec![
            record("new/name", Some("renamed-id"), 50, 0),
            record("no/uuid", Some("late-id"), 40, 0),
            // The same name under another UUID is a different repository.
            record("same/name", Some("recreated-id"), 30, 0),
            record("SAME/NAME", None, 20, 0),
            record("untouched/repo", Some("idle-id"), 10, 0),
        ];
        Availability::annotate(Some(&rollup), &mut records);
        let available = |index: usize| &records[index][AVAILABLE_FIELD];
        assert_eq!(
            available(0),
            &json!({ "issues": 3, "points": 250, "weighted_points": 500, "as_of": as_of })
        );
        assert_eq!(available(1)["issues"], 3);
        assert_eq!(available(2)["issues"], 0);
        assert_eq!(available(3)["weighted_points"], 900);
        assert_eq!(
            available(4),
            &json!({ "issues": 0, "points": 0, "weighted_points": 0, "as_of": as_of })
        );

        Availability::annotate(None, &mut records);
        assert!(records
            .iter()
            .all(|record| record[AVAILABLE_FIELD].is_null()));
    }

    #[test]
    fn available_issues_join_by_their_own_repository_id_before_the_name() {
        let as_of = Utc::now();
        let issue = |id: Option<&str>, name: Option<&str>, points: u64| {
            json!({
                "points": points,
                "pointsMultiplier": 2,
                "repo": { "id": id, "gitHubRepoFullName": name },
            })
        };
        let rollup = Availability::from_issues(
            &[
                // Two repositories whose issues carry no name.
                issue(Some("a-id"), None, 10),
                issue(Some("b-id"), None, 20),
                issue(Some("b-id"), Some(""), 30),
                // A renamed repository under both names.
                issue(Some("c-id"), Some("old/c"), 1),
                issue(Some("c-id"), Some("new/c"), 2),
                // Without a UUID the name joins, in any letter case.
                issue(None, Some("No/Uuid"), 5),
                issue(None, Some("no/uuid"), 5),
            ],
            as_of,
        );
        let mut records = vec![
            record("x/a", Some("a-id"), 0, 0),
            record("x/b", Some("b-id"), 0, 0),
            record("new/c", Some("c-id"), 0, 0),
            record("no/uuid", Some("d-id"), 0, 0),
            record("NO/UUID", None, 0, 0),
        ];
        Availability::annotate(Some(&rollup), &mut records);
        let counts = |index: usize| {
            let available = &records[index][AVAILABLE_FIELD];
            (available["issues"].as_u64(), available["points"].as_u64())
        };
        assert_eq!(counts(0), (Some(1), Some(10)));
        assert_eq!(counts(1), (Some(2), Some(50)));
        assert_eq!(counts(2), (Some(2), Some(3)));
        assert_eq!(counts(3), (Some(2), Some(10)));
        assert_eq!(counts(4), (Some(2), Some(10)));
    }

    #[test]
    fn sorts_descending_with_deterministic_ties_and_unknown_values_last() {
        let mut records = vec![
            record("b/tie", Some("b"), 5, 1),
            record("z/most", Some("z"), 9, 0),
            record("A/tie", Some("a"), 5, 7),
            record("no/count", Some("n"), 0, 3),
        ];
        records[3]
            .as_object_mut()
            .unwrap()
            .remove("issueCount")
            .unwrap();
        sort(&mut records, RepoOrder::Issues);
        assert_eq!(names(&records), ["z/most", "A/tie", "b/tie", "no/count"]);
        sort(&mut records, RepoOrder::Stars);
        assert_eq!(names(&records), ["A/tie", "no/count", "b/tie", "z/most"]);
        // No fork counts at all: Wave's issue count, then the name, decide.
        sort(&mut records, RepoOrder::Forks);
        assert_eq!(names(&records), ["z/most", "A/tie", "b/tie", "no/count"]);

        let rollup = Availability::new(
            &[
                group("b/tie", Some("b"), 4, 100),
                group("A/tie", Some("a"), 4, 300),
                group("no/count", Some("n"), 1, 800),
            ],
            Utc::now(),
        );
        Availability::annotate(Some(&rollup), &mut records);
        sort(&mut records, RepoOrder::Available);
        assert_eq!(names(&records), ["A/tie", "b/tie", "no/count", "z/most"]);
        sort(&mut records, RepoOrder::Weighted);
        assert_eq!(names(&records), ["no/count", "A/tie", "b/tie", "z/most"]);

        // Without a rollup an availability order keeps the issue-count order.
        Availability::annotate(None, &mut records);
        sort(&mut records, RepoOrder::Available);
        assert_eq!(names(&records), ["z/most", "A/tie", "b/tie", "no/count"]);
    }

    #[test]
    fn search_matches_rank_by_name_closeness_then_issue_count() {
        // Wave's own order for `micopay`: featured fuzzy matches first.
        let mut records = vec![
            record("Emmy123222/Stellar-MicroPay", None, 37, 0),
            record("Flamki/stellarmind", None, 24, 0),
            record("Micopay/micopay-protocol", None, 5, 0),
            record("Micopay/micopay-cafe", None, 3, 0),
            record("other/micopay", None, 1, 0),
            record("Micopay/micopay-issuer-os", None, 0, 0),
            record("Zed/Micopay", None, 1, 0),
        ];
        sort_by_name_match(&mut records, "  MICOPAY ");
        assert_eq!(
            names(&records),
            [
                // Bare name equal to the search; ties by issue count, name.
                "other/micopay",
                "Zed/Micopay",
                // Starting with it, owner or bare name.
                "Micopay/micopay-protocol",
                "Micopay/micopay-cafe",
                "Micopay/micopay-issuer-os",
                // Wave's loose matches last, by issue count.
                "Emmy123222/Stellar-MicroPay",
                "Flamki/stellarmind",
            ]
        );

        let mut records = vec![
            record("big/fuzzy", None, 90, 0),
            record("x/has-wallet-core", None, 2, 0),
            record("wallet/tools", None, 1, 0),
            record("Org/Wallet", None, 0, 0),
            record("org/wallet-sdk", None, 4, 0),
        ];
        sort_by_name_match(&mut records, "org/wallet");
        assert_eq!(
            names(&records),
            [
                "Org/Wallet",
                "org/wallet-sdk",
                "big/fuzzy",
                "x/has-wallet-core",
                "wallet/tools"
            ]
        );
        // A bare name equal to the search leads when no full name equals it;
        // every term as a substring outranks a loose match.
        sort_by_name_match(&mut records, "wallet");
        assert_eq!(
            names(&records),
            [
                "Org/Wallet",
                "org/wallet-sdk",
                "wallet/tools",
                "x/has-wallet-core",
                "big/fuzzy"
            ]
        );
        sort_by_name_match(&mut records, "has core");
        assert_eq!(names(&records)[0], "x/has-wallet-core");
        sort_by_name_match(&mut records, "wallet/tools");
        assert_eq!(names(&records)[0], "wallet/tools");
    }
}
