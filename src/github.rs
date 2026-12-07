use serde::Deserialize;
use std::collections::HashSet;
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrKind {
    Review,
    Assignee,
}

impl PrKind {
    pub fn label(&self) -> &'static str {
        match self {
            PrKind::Review => "Review",
            PrKind::Assignee => "Assignee",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReviewStatus {
    Approved,
    ChangesRequested,
    Requested,
    NoReviewer,
}

impl ReviewStatus {
    fn from_raw(decision: Option<&str>, has_review_requests: bool) -> Option<Self> {
        match (decision, has_review_requests) {
            (Some("APPROVED"), _) => Some(ReviewStatus::Approved),
            (Some("CHANGES_REQUESTED"), _) => Some(ReviewStatus::ChangesRequested),
            (_, true) => Some(ReviewStatus::Requested),
            (Some("REVIEW_REQUIRED"), false) => Some(ReviewStatus::NoReviewer),
            _ => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            ReviewStatus::Approved => "Approved",
            ReviewStatus::ChangesRequested => "Changes",
            ReviewStatus::Requested => "Requested",
            ReviewStatus::NoReviewer => "No reviewer",
        }
    }
}

#[derive(Debug, Deserialize)]
struct SearchResponse {
    data: Option<SearchData>,
}

#[derive(Debug, Deserialize)]
struct SearchData {
    search: Option<SearchResult>,
}

#[derive(Debug, Deserialize)]
struct SearchResult {
    nodes: Vec<Option<RawPullRequest>>,
}

#[derive(Debug, Deserialize)]
struct RawPullRequest {
    repository: RepoInfo,
    number: u64,
    title: String,
    author: Option<RawAuthor>,
    #[serde(rename = "updatedAt")]
    updated_at: String,
    url: String,
    #[serde(rename = "isDraft")]
    is_draft: bool,
    #[serde(rename = "reviewDecision")]
    review_decision: Option<String>,
    #[serde(rename = "reviewRequests")]
    review_requests: TotalCount,
    labels: LabelConnection,
}

#[derive(Debug, Deserialize)]
struct TotalCount {
    #[serde(rename = "totalCount")]
    total_count: u64,
}

#[derive(Debug, Deserialize)]
struct RawAuthor {
    #[serde(rename = "__typename")]
    typename: String,
    login: String,
}

#[derive(Debug, Deserialize)]
struct LabelConnection {
    nodes: Vec<LabelInfo>,
}

impl RawPullRequest {
    fn into_pr(self, kind: PrKind) -> PullRequest {
        PullRequest {
            repository: self.repository,
            number: self.number,
            title: self.title,
            author: AuthorInfo {
                login: match self.author {
                    Some(a) if a.typename == "Bot" => format!("{}[bot]", a.login),
                    Some(a) => a.login,
                    None => "ghost".to_string(),
                },
            },
            updated_at: self.updated_at,
            url: self.url,
            labels: self.labels.nodes,
            kind,
            is_draft: self.is_draft,
            review_status: ReviewStatus::from_raw(
                self.review_decision.as_deref(),
                self.review_requests.total_count > 0,
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PullRequest {
    pub repository: RepoInfo,
    pub number: u64,
    pub title: String,
    pub author: AuthorInfo,
    pub updated_at: String,
    pub url: String,
    pub labels: Vec<LabelInfo>,
    pub kind: PrKind,
    pub is_draft: bool,
    pub review_status: Option<ReviewStatus>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Hash)]
pub struct RepoInfo {
    #[serde(rename = "nameWithOwner")]
    pub name_with_owner: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Hash)]
pub struct AuthorInfo {
    pub login: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Hash)]
pub struct LabelInfo {
    pub name: String,
    #[serde(default)]
    pub color: String,
}

impl PullRequest {
    pub fn repo(&self) -> &str {
        &self.repository.name_with_owner
    }

    pub fn author(&self) -> &str {
        &self.author.login
    }

    /// Format updatedAt for display (truncate to minutes)
    pub fn updated_short(&self) -> &str {
        if self.updated_at.len() >= 16 {
            &self.updated_at[..16]
        } else {
            &self.updated_at
        }
    }

    /// Format labels as comma-separated string
    pub fn labels_str(&self) -> String {
        self.labels
            .iter()
            .map(|l| l.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

const SEARCH_QUERY: &str = r#"
query($q: String!) {
  search(query: $q, type: ISSUE, first: 100) {
    nodes {
      ... on PullRequest {
        number
        title
        url
        updatedAt
        isDraft
        reviewDecision
        reviewRequests(first: 1) { totalCount }
        repository { nameWithOwner }
        author { __typename login }
        labels(first: 100) { nodes { name color } }
      }
    }
  }
}
"#;

fn search_prs(qualifier: &str) -> Result<Vec<RawPullRequest>, String> {
    let output = Command::new("gh")
        .args([
            "api",
            "graphql",
            "-f",
            &format!("query={SEARCH_QUERY}"),
            "-f",
            &format!("q=is:pr is:open {qualifier}"),
        ])
        .output()
        .map_err(|e| format!("Failed to run gh: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed = serde_json::from_str::<SearchResponse>(&stdout);
    if let Ok(SearchResponse {
        data: Some(SearchData {
            search: Some(result),
        }),
    }) = parsed
    {
        return Ok(result.nodes.into_iter().flatten().collect());
    }

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("gh command failed: {stderr}"));
    }
    match parsed {
        Err(e) => Err(format!("Failed to parse JSON: {e}")),
        Ok(_) => Err("GraphQL response has no search data".to_string()),
    }
}

pub fn fetch_review_requests() -> Result<Vec<PullRequest>, String> {
    let reviews = search_prs("review-requested:@me")?;
    let assigned = search_prs("assignee:@me")?;

    // Deduplicate: if a PR appears in both, keep it as Review (higher priority)
    let mut seen: HashSet<(String, u64)> = HashSet::new();
    let mut result: Vec<PullRequest> = Vec::new();

    for raw in reviews {
        seen.insert((raw.repository.name_with_owner.clone(), raw.number));
        result.push(raw.into_pr(PrKind::Review));
    }

    for raw in assigned {
        let key = (raw.repository.name_with_owner.clone(), raw.number);
        if !seen.contains(&key) {
            result.push(raw.into_pr(PrKind::Assignee));
        }
    }

    Ok(result)
}
