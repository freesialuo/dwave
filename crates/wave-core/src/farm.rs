//! Authorship concentration of a repository's available issues, to spot
//! templated issue farms: many issues filed by one person, or from one title
//! template. Computed locally from the cached available-issue scope that
//! `dwave repos` already joins for [`crate::repos::AVAILABLE_FIELD`], so it
//! costs no requests.

use crate::filter::repo_name;
use crate::rollup::UNKNOWN_REPO;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};

/// The field `dwave repos` adds to each repository record: `{issues,
/// top_author, top_author_issues, top_author_share, authors, similar_titles,
/// similar_share, sample_title, farm}` over the repository's available
/// issues, or `null` while no complete available-issue scope is cached.
pub const AUTHORSHIP_FIELD: &str = "dwave_authorship";

/// A repository needs at least this many available issues to be a farm.
pub const FARM_MIN_ISSUES: u64 = 10;
/// Share of available issues filed by one author that marks a farm.
pub const FARM_AUTHOR_SHARE: f64 = 0.8;
/// Share of available issues in one similar-title cluster that marks a farm.
pub const FARM_TITLE_SHARE: f64 = 0.5;
/// Token Jaccard similarity at which a title joins a cluster.
pub const TITLE_SIMILARITY: f64 = 0.6;
/// Normalised title tokens compared, from the start of the title.
pub const TITLE_TOKENS: usize = 12;
/// Placeholder token for numbers, code identifiers and quoted spans.
const PLACEHOLDER: &str = "<x>";
/// Characters of the sample title kept in the human-readable note.
const SAMPLE_CHARS: usize = 60;

/// A title's comparable tokens: lowercase words, with numbers, code
/// identifiers (`snake_case`, `camelCase`, paths, calls) and backtick- or
/// double-quoted spans each replaced by one placeholder, so titles cut from
/// one template with different subjects compare equal. Keeps the first
/// [`TITLE_TOKENS`] tokens.
pub fn title_tokens(title: &str) -> Vec<String> {
    let mut flat = String::with_capacity(title.len());
    let mut quote: Option<char> = None;
    for c in title.chars() {
        match quote {
            Some(open) if c == open => quote = None,
            Some(_) => {}
            None if c == '`' || c == '"' => {
                quote = Some(c);
                flat.push(' ');
                flat.push_str(PLACEHOLDER);
                flat.push(' ');
            }
            None => flat.push(c),
        }
    }
    let mut tokens = Vec::new();
    for word in flat.split_whitespace() {
        if word == PLACEHOLDER {
            tokens.push(PLACEHOLDER.to_owned());
            continue;
        }
        let word = word.trim_start_matches(|c: char| !c.is_alphanumeric());
        // In alpha(), the opening parenthesis is significant even when every
        // character after the identifier is punctuation.
        let call = word.contains('(');
        let word = word.trim_end_matches(|c: char| !c.is_alphanumeric());
        if word.is_empty() {
            continue;
        }
        let camel =
            word.chars().any(char::is_lowercase) && word.chars().skip(1).any(char::is_uppercase);
        let code = word.chars().any(|c| c.is_ascii_digit())
            || word.contains(['_', '/', '.', '#', '@', '<', '>'])
            || word.contains("::");
        if call || camel || code {
            tokens.push(PLACEHOLDER.to_owned());
            continue;
        }
        tokens.extend(
            word.split(|c: char| !c.is_alphanumeric())
                .filter(|part| !part.is_empty())
                .map(str::to_lowercase),
        );
    }
    tokens.truncate(TITLE_TOKENS);
    tokens
}

/// Jaccard similarity of two token sets; two empty sets are not similar.
fn jaccard(left: &BTreeSet<String>, right: &BTreeSet<String>) -> f64 {
    let union = left.union(right).count();
    if union == 0 {
        return 0.0;
    }
    left.intersection(right).count() as f64 / union as f64
}

/// The largest cluster of similar titles: its size and representative title.
/// Titles are clustered greedily in sorted order, each joining the most
/// similar cluster representative at or above [`TITLE_SIMILARITY`], so the
/// result is the same for any input order. Titles without tokens are left
/// out.
pub fn largest_title_cluster<'a>(
    titles: impl IntoIterator<Item = &'a str>,
) -> (u64, Option<&'a str>) {
    let mut items: Vec<(Vec<String>, &str)> = titles
        .into_iter()
        .map(|title| (title_tokens(title), title.trim()))
        .filter(|(tokens, _)| !tokens.is_empty())
        .collect();
    items.sort();
    // (representative tokens, representative title, size)
    let mut clusters: Vec<(BTreeSet<String>, &str, u64)> = Vec::new();
    for (tokens, title) in items {
        let set: BTreeSet<String> = tokens.into_iter().collect();
        let mut best: Option<(usize, f64)> = None;
        for (index, (representative, _, _)) in clusters.iter().enumerate() {
            let score = jaccard(&set, representative);
            if score >= TITLE_SIMILARITY && best.is_none_or(|(_, top)| score > top) {
                best = Some((index, score));
            }
        }
        match best {
            Some((index, _)) => clusters[index].2 += 1,
            None => clusters.push((set, title, 1)),
        }
    }
    let mut largest: Option<&(BTreeSet<String>, &str, u64)> = None;
    for cluster in &clusters {
        if largest.is_none_or(|top| cluster.2 > top.2) {
            largest = Some(cluster);
        }
    }
    largest.map_or((0, None), |(_, title, size)| (*size, Some(*title)))
}

fn share(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        return 0.0;
    }
    (part as f64 / whole as f64 * 1000.0).round() / 1000.0
}

/// Whether a repository's concentration marks it as a templated issue farm:
/// at least [`FARM_MIN_ISSUES`] available issues, and one author filed at
/// least [`FARM_AUTHOR_SHARE`] of them or at least [`FARM_TITLE_SHARE`] share
/// one title template.
pub fn is_farm(issues: u64, top_author_issues: u64, similar_titles: u64) -> bool {
    issues >= FARM_MIN_ISSUES
        && (top_author_issues as f64 >= FARM_AUTHOR_SHARE * issues as f64
            || similar_titles as f64 >= FARM_TITLE_SHARE * issues as f64)
}

/// The [`AUTHORSHIP_FIELD`] object for one repository's available issues.
pub fn authorship(issues: &[&Value]) -> Value {
    // Logins are case-insensitive; the smallest spelling seen is shown.
    let mut authors: HashMap<String, (u64, &str)> = HashMap::new();
    for issue in issues {
        let Some(login) = issue["gitHubAuthorLogin"]
            .as_str()
            .map(str::trim)
            .filter(|login| !login.is_empty())
        else {
            continue;
        };
        let entry = authors.entry(login.to_lowercase()).or_insert((0, login));
        entry.0 += 1;
        entry.1 = entry.1.min(login);
    }
    let top = authors
        .iter()
        .max_by(|(left_key, left), (right_key, right)| {
            left.0.cmp(&right.0).then_with(|| right_key.cmp(left_key))
        })
        .map(|(_, (count, login))| (*count, *login));
    let (similar, sample) =
        largest_title_cluster(issues.iter().filter_map(|issue| issue["title"].as_str()));
    let total = issues.len() as u64;
    let top_issues = top.map_or(0, |(count, _)| count);
    json!({
        "issues": total,
        "top_author": top.map(|(_, login)| login),
        "top_author_issues": top_issues,
        "top_author_share": share(top_issues, total),
        "authors": authors.len(),
        "similar_titles": similar,
        "similar_share": share(similar, total),
        "sample_title": sample,
        "farm": is_farm(total, top_issues, similar),
    })
}

/// The available issues indexed for joining onto repository records the way
/// [`crate::repos::AVAILABLE_FIELD`] joins: by `repo.id`, or by
/// case-insensitive name when either side has no UUID.
struct Index<'a> {
    by_id: HashMap<&'a str, Vec<&'a Value>>,
    without_id: HashMap<String, Vec<&'a Value>>,
    by_name: HashMap<String, Vec<&'a Value>>,
}

impl<'a> Index<'a> {
    fn new(issues: &'a [Value]) -> Self {
        let mut index = Self {
            by_id: HashMap::new(),
            without_id: HashMap::new(),
            by_name: HashMap::new(),
        };
        for issue in issues {
            let name = repo_name(issue)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(UNKNOWN_REPO)
                .to_ascii_lowercase();
            match issue["repo"]["id"].as_str().filter(|id| !id.is_empty()) {
                Some(id) => index.by_id.entry(id).or_default().push(issue),
                None => index
                    .without_id
                    .entry(name.clone())
                    .or_default()
                    .push(issue),
            }
            index.by_name.entry(name).or_default().push(issue);
        }
        index
    }

    fn issues(&self, record: &Value) -> Vec<&'a Value> {
        let name = repo_name(record).map(|name| name.trim().to_ascii_lowercase());
        let named = |index: &HashMap<String, Vec<&'a Value>>| {
            name.as_ref()
                .and_then(|name| index.get(name))
                .cloned()
                .unwrap_or_default()
        };
        match record["repo"]["id"].as_str().filter(|id| !id.is_empty()) {
            Some(id) => {
                let mut issues = self.by_id.get(id).cloned().unwrap_or_default();
                issues.extend(named(&self.without_id));
                issues
            }
            None => named(&self.by_name),
        }
    }
}

/// Sets [`AUTHORSHIP_FIELD`] on every record from the complete available
/// issue scope; `null` without one.
pub fn annotate(available: Option<&[Value]>, records: &mut [Value]) {
    let index = available.map(Index::new);
    for record in records {
        let value = index
            .as_ref()
            .map_or(Value::Null, |index| authorship(&index.issues(record)));
        if let Some(fields) = record.as_object_mut() {
            fields.insert(AUTHORSHIP_FIELD.into(), value);
        }
    }
}

/// Whether a record's [`AUTHORSHIP_FIELD`] marks it as a farm.
pub fn record_is_farm(record: &Value) -> bool {
    record[AUTHORSHIP_FIELD]["farm"] == true
}

/// A one-line human note for a farm's [`AUTHORSHIP_FIELD`] value, such as
/// `FARM  90/90 by alice (100%) · 88/90 similar titles (98%), e.g. "…"`;
/// `None` unless it is marked as a farm.
pub fn farm_note(authorship: &Value) -> Option<String> {
    if authorship["farm"] != true {
        return None;
    }
    let total = authorship["issues"].as_u64().unwrap_or(0);
    let percent = |field: &str| (authorship[field].as_f64().unwrap_or(0.0) * 100.0).round();
    let mut note = format!(
        "FARM  {}/{total} by {} ({}%) · {}/{total} similar titles ({}%)",
        authorship["top_author_issues"].as_u64().unwrap_or(0),
        authorship["top_author"].as_str().unwrap_or("-"),
        percent("top_author_share"),
        authorship["similar_titles"].as_u64().unwrap_or(0),
        percent("similar_share"),
    );
    if let Some(sample) = authorship["sample_title"].as_str() {
        let mut chars = sample.chars();
        let mut cut: String = chars.by_ref().take(SAMPLE_CHARS).collect();
        if chars.next().is_some() {
            cut.push('…');
        }
        note.push_str(&format!(", e.g. \"{cut}\""));
    }
    Some(note)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(repo: &str, author: &str, title: &str) -> Value {
        json!({
            "title": title,
            "gitHubAuthorLogin": author,
            "repo": { "id": format!("{repo}-id"), "gitHubRepoFullName": repo },
        })
    }

    fn record(repo: &str, id: Option<&str>) -> Value {
        json!({ "id": format!("program-repo-{repo}"), "repo": { "id": id, "gitHubRepoFullName": repo } })
    }

    /// 12 issues from one template by one author, plus 2 others.
    fn templated() -> Vec<Value> {
        let subjects = [
            "parse_amount",
            "`max_fee`",
            "Vault::withdraw",
            "u64 overflow",
            "ledger 42",
            "`deposit()`",
            "split_route",
            "`swap`",
            "fee_bps",
            "`claim`",
            "nonce_check",
            "`ttl_bump`",
        ];
        let mut issues: Vec<Value> = subjects
            .iter()
            .map(|subject| {
                issue(
                    "farm/tests",
                    "template-bot",
                    &format!("Pin {subject} boundary behaviour"),
                )
            })
            .collect();
        issues.push(issue(
            "farm/tests",
            "Template-Bot",
            "Document the release process",
        ));
        issues.push(issue("farm/tests", "helper", "Fix CI cache"));
        issues
    }

    fn diverse() -> Vec<Value> {
        [
            "Improve empty-state handling",
            "Add dark mode toggle",
            "Fix crash when wallet disconnects",
            "Write integration tests for the indexer",
            "Support multiple currencies in invoices",
            "Refactor storage layer",
            "Document the deployment process",
            "Add pagination to the activity feed",
            "Localise error messages",
            "Speed up cold start",
            "Validate addresses before submit",
            "Migrate CI to the new runner",
        ]
        .iter()
        .enumerate()
        .map(|(index, title)| issue("org/diverse", &format!("author-{}", index % 6), title))
        .collect()
    }

    #[test]
    fn bare_function_calls_normalize_without_collapsing_parenthetical_prose() {
        assert_eq!(title_tokens("Fix alpha()"), title_tokens("Fix beta(),"));
        assert_eq!(title_tokens("Fix alpha()"), ["fix", PLACEHOLDER]);
        assert_eq!(title_tokens("Fix (typo)"), ["fix", "typo"]);
    }

    #[test]
    fn titles_normalise_identifiers_numbers_and_quotes_to_one_placeholder() {
        assert_eq!(
            title_tokens("Pin `max_fee` boundary behaviour (#12)"),
            ["pin", "<x>", "boundary", "behaviour", "<x>"]
        );
        assert_eq!(
            title_tokens("[Test] Pin Vault::withdraw boundary-behaviour!"),
            ["test", "pin", "<x>", "boundary", "behaviour"]
        );
        assert_eq!(
            title_tokens("Add getUserById to api/v2"),
            ["add", "<x>", "to", "<x>"]
        );
        assert_eq!(title_tokens("  ...  "), Vec::<String>::new());
        let long = "one two three four five six seven eight nine ten eleven twelve thirteen";
        assert_eq!(title_tokens(long).len(), TITLE_TOKENS);
    }

    #[test]
    fn clusters_templated_titles_deterministically() {
        let titles = [
            "Pin `a` boundary behaviour",
            "Fix crash on launch",
            "Pin parse_x boundary behaviour",
            "Pin 7 boundary behaviour",
            "Add dark mode",
        ];
        let (size, sample) = largest_title_cluster(titles);
        assert_eq!(size, 3);
        assert!(sample.unwrap().starts_with("Pin "));
        // Any input order gives the same answer.
        let mut reversed = titles;
        reversed.reverse();
        assert_eq!(largest_title_cluster(reversed), (size, sample));
        assert_eq!(largest_title_cluster(["", "  "]), (0, None));
        // All distinct: the largest cluster is a single title.
        assert_eq!(largest_title_cluster(["Alpha task", "Beta job"]).0, 1);
    }

    #[test]
    fn thresholds_need_enough_issues_and_a_strong_concentration() {
        assert!(!is_farm(FARM_MIN_ISSUES - 1, FARM_MIN_ISSUES - 1, 0));
        assert!(is_farm(10, 8, 0));
        assert!(!is_farm(10, 7, 4));
        assert!(is_farm(10, 1, 5));
        assert!(!is_farm(0, 0, 0));
    }

    #[test]
    fn flags_a_templated_farm_but_not_a_diverse_or_small_repository() {
        let mut issues = templated();
        issues.extend(diverse());
        // A small single-author repository stays below the minimum.
        for index in 0..5 {
            issues.push(issue("solo/small", "solo", &format!("Pin case {index}")));
        }
        let mut records = vec![
            record("farm/tests", Some("farm/tests-id")),
            record("org/diverse", Some("org/diverse-id")),
            record("solo/small", Some("solo/small-id")),
            record("empty/repo", Some("empty-id")),
        ];
        annotate(Some(&issues), &mut records);

        let farm = &records[0][AUTHORSHIP_FIELD];
        assert_eq!(farm["issues"], 14);
        // Logins match case-insensitively.
        assert_eq!(farm["top_author"], "Template-Bot");
        assert_eq!(farm["top_author_issues"], 13);
        assert_eq!(farm["top_author_share"], 0.929);
        assert_eq!(farm["authors"], 2);
        assert_eq!(farm["similar_titles"], 12);
        assert_eq!(farm["similar_share"], 0.857);
        assert!(farm["sample_title"].as_str().unwrap().starts_with("Pin "));
        assert_eq!(farm["farm"], true);
        assert!(record_is_farm(&records[0]));
        let note = farm_note(farm).unwrap();
        assert!(
            note.starts_with(
                "FARM  13/14 by Template-Bot (93%) · 12/14 similar titles (86%), e.g. \"Pin "
            ),
            "{note}"
        );

        let diverse = &records[1][AUTHORSHIP_FIELD];
        assert_eq!(diverse["issues"], 12);
        assert_eq!(diverse["authors"], 6);
        assert_eq!(diverse["top_author_issues"], 2);
        assert_eq!(diverse["farm"], false);
        assert!(diverse["similar_titles"].as_u64().unwrap() <= 2);
        assert_eq!(farm_note(diverse), None);

        let small = &records[2][AUTHORSHIP_FIELD];
        assert_eq!(small["top_author_share"], 1.0);
        assert_eq!(small["similar_share"], 1.0);
        assert_eq!(small["farm"], false);

        assert_eq!(
            records[3][AUTHORSHIP_FIELD],
            json!({
                "issues": 0, "top_author": null, "top_author_issues": 0,
                "top_author_share": 0.0, "authors": 0, "similar_titles": 0,
                "similar_share": 0.0, "sample_title": null, "farm": false,
            })
        );

        annotate(None, &mut records);
        assert!(records
            .iter()
            .all(|record| record[AUTHORSHIP_FIELD].is_null()));
        assert!(!record_is_farm(&records[0]));
    }

    #[test]
    fn joins_like_availability_by_id_then_name() {
        let mut nameless = issue("x", "a", "One");
        nameless["repo"]["gitHubRepoFullName"] = Value::Null;
        let mut without_id = issue("No/Uuid", "b", "Two");
        without_id["repo"]["id"] = Value::Null;
        let issues = vec![nameless, without_id];
        let mut records = vec![
            record("named/elsewhere", Some("x-id")),
            record("no/uuid", Some("late-id")),
            record("NO/UUID", None),
        ];
        annotate(Some(&issues), &mut records);
        assert_eq!(records[0][AUTHORSHIP_FIELD]["top_author"], "a");
        assert_eq!(records[1][AUTHORSHIP_FIELD]["top_author"], "b");
        assert_eq!(records[2][AUTHORSHIP_FIELD]["top_author"], "b");
    }
}
