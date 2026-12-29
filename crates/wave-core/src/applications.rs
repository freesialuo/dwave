//! Drips Wave applications as GitHub shows them.
//!
//! The public Wave API reports no applications (`pendingApplicationsCount`
//! can stay at 0). When someone applies through Drips, Drips posts a comment
//! on the GitHub issue from the applicant's own account saying that they
//! "have applied to work on this issue". Those comments are the only signal
//! of visible application history, and these helpers read them. They do
//! not establish whether an application is still pending.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The words of a Drips application comment, compared in lower case.
pub const APPLICATION_PHRASE: &str = "has applied to work on this issue";

/// A resolved Wave. The end is exclusive, including for historical waves.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ApplicantWave {
    pub number: u64,
    pub since: DateTime<Utc>,
    pub until: DateTime<Utc>,
}

impl ApplicantWave {
    /// An observation made before the wave began (or before its end once
    /// it is over) cannot establish an upper bound for that wave.
    pub(crate) fn earliest_sample(self, now: DateTime<Utc>) -> DateTime<Utc> {
        if now >= self.until {
            self.until
        } else {
            self.since
        }
    }
}

/// The application comments found on one GitHub issue.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct GhApplications {
    /// Distinct applicants.
    pub count: u64,
    /// Their GitHub logins, earliest application first.
    pub applicants: Vec<String>,
    /// When the earliest visible application comment was posted.
    /// Absent in older cached summaries and when no timestamp is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_at: Option<DateTime<Utc>>,
    /// When the most recent application comment was posted.
    pub latest_at: Option<DateTime<Utc>>,
    /// Some comments or their applicant details could not be read.
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

impl GhApplications {
    /// Whether this issue has at most `max` distinct visible applicants.
    /// A lower bound can rule out a match; confirming one needs a full read.
    pub fn at_most(&self, max: u64) -> Option<bool> {
        if self.count > max {
            Some(false)
        } else {
            (!self.truncated).then_some(true)
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// One issue comment, as either GitHub API reports it.
#[derive(Clone, Copy, Debug)]
pub struct Comment<'a> {
    /// The author's login; `None` for a deleted account.
    pub author: Option<&'a str>,
    /// The author is a bot (GraphQL `__typename: Bot`, REST `type: Bot`).
    pub bot: bool,
    pub created_at: Option<DateTime<Utc>>,
    pub body: &'a str,
}

/// Whether a comment body announces a Drips application. The phrase is
/// matched case-insensitively, ignoring Markdown emphasis and line breaks,
/// but not inside quoted lines (`> …`), which repeat someone else's words.
pub fn is_application_comment(body: &str) -> bool {
    let mut start = 0;
    if body.contains('>') {
        // The parser's source range includes lazy paragraph continuations that carry no '>'.
        for (event, range) in pulldown_cmark::Parser::new(body).into_offset_iter() {
            if matches!(
                event,
                pulldown_cmark::Event::Start(pulldown_cmark::Tag::BlockQuote(_))
            ) && range.start >= start
            {
                if contains_application_phrase(&body[start..range.start]) {
                    return true;
                }
                start = range.end;
            }
        }
    }
    contains_application_phrase(&body[start..])
}

fn contains_application_phrase(body: &str) -> bool {
    let text: String = body
        .lines()
        .filter(|line| !line.trim_start().starts_with('>'))
        .flat_map(|line| line.chars().chain([' ']))
        .filter(|character| !matches!(character, '*' | '_' | '`' | '~'))
        .flat_map(char::to_lowercase)
        .collect();
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .contains(APPLICATION_PHRASE)
}

/// The login of the user a comment shows applying, if it is a Drips
/// application comment: Drips posts it from the applicant's account. Bots
/// and deleted accounts never count as applicants.
pub fn applicant<'a>(comment: &Comment<'a>) -> Option<&'a str> {
    let login = comment.author.filter(|login| !login.trim().is_empty())?;
    if comment.bot || login.to_ascii_lowercase().ends_with("[bot]") {
        return None;
    }
    is_application_comment(comment.body).then_some(login)
}

/// A visible application from an account GitHub cannot identify.
pub(crate) fn unidentified_applicant(comment: &Comment<'_>) -> bool {
    !comment.bot
        && comment.author.is_none_or(|login| login.trim().is_empty())
        && is_application_comment(comment.body)
}

/// Collects the applications among an issue's comments, in any order.
/// `truncated` says that only the most recent comments were given.
pub fn scan<'a>(
    comments: impl IntoIterator<Item = Comment<'a>>,
    truncated: bool,
) -> GhApplications {
    let mut evidence = Evidence {
        truncated,
        ..Evidence::default()
    };
    for comment in comments {
        evidence.record(Some(comment));
    }
    evidence.summary()
}

/// Retain every application, including reapplications by the same user.
/// Only login and time are needed to reproject the cache for another wave.
pub(crate) type Events = Vec<(Option<DateTime<Utc>>, String)>;

#[derive(Default)]
pub(crate) struct Evidence {
    pub events: Events,
    pub truncated: bool,
}

impl Evidence {
    pub fn record(&mut self, comment: Option<Comment<'_>>) {
        let Some(comment) = comment else {
            self.truncated = true;
            return;
        };
        if let Some(login) = applicant(&comment) {
            self.events.push((comment.created_at, login.to_owned()));
        } else {
            self.truncated |= unidentified_applicant(&comment);
        }
    }

    pub fn summary(&self) -> GhApplications {
        summarize(self.events.iter().cloned(), self.truncated)
    }
}

pub(crate) fn in_wave(events: &Events, wave: ApplicantWave, truncated: bool) -> GhApplications {
    // A missing timestamp affects only the windowed count. Its author
    // still contributes to the all-history count.
    let incomplete = truncated || events.iter().any(|(at, _)| at.is_none());
    let visible = wave_events(events, wave).map(|(at, login)| (Some(at), login.to_owned()));
    summarize(visible, incomplete)
}

pub(crate) fn wave_events(
    events: &Events,
    wave: ApplicantWave,
) -> impl Iterator<Item = (DateTime<Utc>, &str)> {
    events.iter().filter_map(move |(at, login)| {
        let at = (*at)?;
        (wave.since..wave.until)
            .contains(&at)
            .then_some((at, login.as_str()))
    })
}

/// The applications from `(posted at, applicant)` pairs already found by
/// [`applicant`], in any order.
pub fn summarize(
    found: impl IntoIterator<Item = (Option<DateTime<Utc>>, String)>,
    truncated: bool,
) -> GhApplications {
    let mut found: Vec<_> = found.into_iter().collect();
    // Earliest first; a comment without a time sorts before the rest.
    found.sort();
    let mut known = BTreeSet::new();
    let mut applicants = Vec::new();
    for (_, login) in &found {
        if known.insert(login.to_ascii_lowercase()) {
            applicants.push(login.clone());
        }
    }
    GhApplications {
        count: applicants.len() as u64,
        applicants,
        first_at: found.first().and_then(|(at, _)| *at),
        latest_at: found.last().and_then(|(at, _)| *at),
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(time: &str) -> Option<DateTime<Utc>> {
        Some(time.parse().unwrap())
    }

    fn comment<'a>(author: &'a str, time: &str, body: &'a str) -> Comment<'a> {
        Comment {
            author: Some(author),
            bot: false,
            created_at: at(time),
            body,
        }
    }

    #[test]
    fn the_phrase_matches_whatever_its_case_or_markup() {
        for body in [
            "has applied to work on this issue",
            "@alice Has Applied To Work On This Issue as part of the Drips Wave program.",
            "Hi! **has applied** to work on\nthis issue",
            "> an earlier message\n\nAlice has applied to work on this issue.",
            "> earlier text\n# Alice has applied to work on this issue",
            "`has applied to work on this issue`",
        ] {
            assert!(is_application_comment(body), "{body}");
        }
        for body in [
            "",
            "I would like to work on this issue",
            "has applied to work on this",
            "> bob has applied to work on this issue\nIs bob still on it?",
            "> The previous notification says:\nAlice has applied to work on this issue.",
            ">> Earlier message:\nAlice has applied to work on this issue.",
        ] {
            assert!(!is_application_comment(body), "{body}");
        }
    }

    #[test]
    fn bots_deleted_accounts_and_other_comments_are_not_applicants() {
        let phrase = "has applied to work on this issue";
        let time = "2026-12-16T08:00:00Z";
        assert_eq!(applicant(&comment("alice", time, phrase)), Some("alice"));
        assert_eq!(applicant(&comment("drips[bot]", time, phrase)), None);
        let bot = Comment {
            bot: true,
            ..comment("drips-wave", time, phrase)
        };
        assert_eq!(applicant(&bot), None);
        let ghost = Comment {
            author: None,
            ..comment("", time, phrase)
        };
        assert_eq!(applicant(&ghost), None);
        assert_eq!(applicant(&comment("bob", time, "Can I take this?")), None);
    }

    #[test]
    fn applicants_are_distinct_in_order_of_their_first_application() {
        let phrase = "has applied to work on this issue";
        let found = scan(
            [
                comment("carol", "2026-12-16T09:00:00Z", phrase),
                comment("alice", "2026-12-15T09:00:00Z", phrase),
                comment("Alice", "2026-12-16T10:00:00Z", phrase),
                comment("dave", "2026-12-16T11:00:00Z", "looks hard"),
            ],
            true,
        );
        assert_eq!(
            found,
            GhApplications {
                count: 2,
                applicants: vec!["alice".into(), "carol".into()],
                first_at: at("2026-12-15T09:00:00Z"),
                latest_at: at("2026-12-16T10:00:00Z"),
                truncated: true,
            }
        );
        assert_eq!(scan([], false), GhApplications::default());
    }

    #[test]
    fn waves_filter_each_application_before_deduplicating() {
        let start = at("2026-03-02T00:00:00Z");
        let later = at("2026-03-02T01:00:00Z");
        let end = at("2026-03-03T00:00:00Z");
        let wave = ApplicantWave {
            number: 2,
            since: start.unwrap(),
            until: end.unwrap(),
        };
        let mut events = vec![
            (end, "bob".into()),
            (at("2026-03-01T23:59:59Z"), "alice".into()),
            (later, "alice".into()),
            (start, "Alice".into()),
        ];
        let scoped = in_wave(&events, wave, false);
        assert_eq!(scoped.applicants, ["Alice"]);
        assert_eq!((scoped.first_at, scoped.latest_at), (start, later));
        assert_eq!(scoped.at_most(1), Some(true));
        assert_eq!(in_wave(&events, wave, true).at_most(1), None);
        events.push((None, "carol".into()));
        let undated = in_wave(&events, wave, false);
        assert_eq!(undated.at_most(1), None);
        assert_eq!(undated.at_most(0), Some(false));
        assert_eq!(summarize(events, false).at_most(3), Some(true));
    }

    #[test]
    fn the_bound_requires_complete_evidence_to_confirm_a_match() {
        let complete = GhApplications {
            count: 2,
            ..GhApplications::default()
        };
        assert_eq!(complete.at_most(1), Some(false));
        assert_eq!(complete.at_most(2), Some(true));
        let truncated = GhApplications {
            truncated: true,
            ..complete
        };
        assert_eq!(truncated.at_most(1), Some(false));
        assert_eq!(truncated.at_most(2), None);
        let deleted = Comment {
            author: None,
            bot: false,
            created_at: at("2026-12-16T10:00:00Z"),
            body: APPLICATION_PHRASE,
        };
        assert_eq!(scan([deleted], false).at_most(0), None);
        assert_eq!(scan([], false).at_most(0), Some(true));
    }

    #[test]
    fn serializes_without_a_false_truncated_flag() {
        let value = serde_json::to_value(GhApplications::default()).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"count": 0, "applicants": [], "latest_at": null})
        );
        let back: GhApplications = serde_json::from_value(value).unwrap();
        assert!(!back.truncated);
    }
}
