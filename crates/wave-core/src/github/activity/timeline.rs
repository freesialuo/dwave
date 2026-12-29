use super::*;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct VisibleApplication {
    pub login: String,
    pub at: DateTime<Utc>,
    pub url: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ApplicationTimelineEvent {
    pub kind: AssignmentKind,
    pub at: DateTime<Utc>,
    pub assignee: Option<String>,
    pub actor: Option<String>,
    /// A lower bound when the comments were truncated.
    pub visible_applicant_count: Option<usize>,
    pub selected_user_position: Option<usize>,
    pub assignee_position: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct ApplicationTimeline {
    pub repo: String,
    pub number: u64,
    pub issue_url: String,
    pub observed_at: Option<DateTime<Utc>>,
    pub partial: bool,
    pub timeline_complete: bool,
    pub applications_complete: bool,
    pub applications: Vec<VisibleApplication>,
    pub events: Vec<ApplicationTimelineEvent>,
    /// Assignment events before wave end support this state, once the wave ends.
    pub wave_end_assignees: Option<Vec<String>>,
    /// The assignee snapshot GitHub returned at `observed_at`.
    pub current_assignees: Option<Vec<String>>,
}

impl ApplicationTimeline {
    fn missing(repo: &str, number: u64) -> Self {
        Self {
            repo: repo.to_owned(),
            number,
            issue_url: format!("https://github.com/{repo}/issues/{number}"),
            observed_at: None,
            partial: true,
            timeline_complete: false,
            applications_complete: false,
            applications: Vec::new(),
            events: Vec::new(),
            wave_end_assignees: None,
            current_assignees: None,
        }
    }
}

#[derive(Debug)]
pub struct ApplicationTimelineBatch {
    pub rows: Vec<ApplicationTimeline>,
    pub warnings: Vec<String>,
    pub partial: bool,
}

pub(super) fn login(value: &Value) -> Option<String> {
    value["login"]
        .as_str()
        .filter(|login| !login.trim().is_empty())
        .map(str::to_ascii_lowercase)
}

pub(super) fn comment_url(repo: &str, number: u64, value: &Value) -> Option<String> {
    let value = value.as_str()?;
    let (issue, fragment) = value.split_once("#issuecomment-")?;
    let id = fragment.parse::<u64>().ok()?;
    (id > 0
        && fragment.bytes().all(|byte| byte.is_ascii_digit())
        && issue.eq_ignore_ascii_case(&format!("https://github.com/{repo}/issues/{number}")))
    .then(|| value.to_owned())
}

#[derive(Deserialize, Serialize)]
pub(super) struct TimelineEvidence {
    pub(super) applications: Vec<VisibleApplication>,
    current_assignees: Option<Vec<String>>,
}

impl TimelineEvidence {
    pub(super) fn parse(node: &Value, applications: Vec<VisibleApplication>) -> Self {
        let assignees = &node["assignees"];
        let current_assignees = assignees["nodes"]
            .as_array()
            .filter(|_| assignees["pageInfo"]["hasNextPage"] == false)
            .and_then(|nodes| nodes.iter().map(login).collect::<Option<BTreeSet<_>>>())
            .map(|names| names.into_iter().collect());
        Self {
            applications,
            current_assignees,
        }
    }
}

pub(in crate::github) struct TimelineProjection {
    rows: BTreeMap<u64, ApplicationTimeline>,
    window: Range<DateTime<Utc>>,
    selected_login: String,
    legacy: usize,
    missing_details: usize,
}

impl TimelineProjection {
    pub(super) fn observe(
        &mut self,
        number: u64,
        history: &History,
        at: DateTime<Utc>,
        stale: bool,
    ) {
        let row = self.rows.get_mut(&number).expect("requested issue");
        row.observed_at = Some(at);
        row.timeline_complete = !history.events_truncated;
        let evidence = history.timeline_evidence.as_ref();
        self.legacy += usize::from(evidence.is_none());
        let window = &self.window;
        if let Some(evidence) = evidence {
            row.current_assignees = evidence.current_assignees.clone();
            row.applications = evidence
                .applications
                .iter()
                .filter(|item| window.contains(&item.at) && item.at <= at)
                .cloned()
                .collect();
            row.applications
                .sort_by(|a, b| (a.at, &a.login).cmp(&(b.at, &b.login)));
            row.applications_complete = !history.applications_truncated;
        }
        for event in history
            .events
            .iter()
            .take_while(|event| event.at <= at && event.at < window.end)
        {
            if !window.contains(&event.at) {
                continue;
            }
            let mut record = ApplicationTimelineEvent {
                kind: event.kind,
                at: event.at,
                assignee: event.login.clone(),
                actor: event.actor.clone(),
                visible_applicant_count: None,
                selected_user_position: None,
                assignee_position: None,
            };
            if evidence.is_some() && event.kind == AssignmentKind::Assigned {
                let mut first = BTreeMap::new();
                for item in row
                    .applications
                    .iter()
                    .take_while(|item| item.at < event.at)
                {
                    first.entry(item.login.as_str()).or_insert(item.at);
                }
                record.visible_applicant_count = Some(first.len());
                if row.applications_complete {
                    record.selected_user_position = position(&first, &self.selected_login);
                    record.assignee_position = event
                        .login
                        .as_deref()
                        .and_then(|login| position(&first, login));
                }
            }
            row.events.push(record);
        }

        if row.timeline_complete && at >= window.end {
            let mut active = BTreeSet::new();
            for event in history
                .events
                .iter()
                .take_while(|event| event.at < window.end)
            {
                if let Some(login) = &event.login {
                    match event.kind {
                        AssignmentKind::Assigned => active.insert(login.clone()),
                        AssignmentKind::Unassigned => active.remove(login),
                    };
                }
            }
            row.wave_end_assignees = Some(active.into_iter().collect());
        }
        let missing_details =
            row.current_assignees.is_none() || row.applications.iter().any(|app| app.url.is_none());
        self.missing_details += usize::from(evidence.is_some() && missing_details);
        row.partial =
            stale || !row.timeline_complete || !row.applications_complete || missing_details;
    }
}

fn position(first: &BTreeMap<&str, DateTime<Utc>>, login: &str) -> Option<usize> {
    let at = first.get(login)?;
    let earlier = first.values().filter(|other| *other < at).count();
    let tied = first.values().filter(|other| *other == at).count() > 1;
    (!tied).then_some(earlier + 1)
}

impl GitHubClient {
    /// Read visible application and assignment evidence for issues the caller
    /// has selected, reusing the same pages as repository activity and triage.
    pub fn application_timeline(
        &self,
        store: &Store,
        issues: (&str, &[u64]),
        window: Range<DateTime<Utc>>,
        login: &str,
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<ApplicationTimelineBatch> {
        let repo = valid_repo(issues.0)?;
        let mut projection = TimelineProjection {
            rows: issues
                .1
                .iter()
                .map(|&number| (number, ApplicationTimeline::missing(&repo, number)))
                .collect(),
            window: window.clone(),
            selected_login: login.to_ascii_lowercase(),
            legacy: 0,
            missing_details: 0,
        };
        let batch = self.collect_activity(
            store,
            (&repo, issues.1),
            window,
            freshness,
            now,
            Projection::Timeline(&mut projection),
        )?;
        let rows: Vec<_> = projection.rows.into_values().collect();
        let mut warnings = batch.warnings;
        if projection.legacy > 0 {
            warnings.push(format!(
                "legacy GitHub activity cache entries lack applicant evidence for {} issue(s); refresh online for an application timeline",
                projection.legacy
            ));
        }
        if projection.missing_details > 0 {
            warnings.push(format!(
                "GitHub application links or current assignees are incomplete for {} issue(s)",
                projection.missing_details
            ));
        }
        Ok(ApplicationTimelineBatch {
            partial: batch.partial || rows.iter().any(|row| row.partial),
            warnings,
            rows,
        })
    }
}
