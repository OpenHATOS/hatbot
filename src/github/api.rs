//! REST calls against the GitHub API.

use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};
use url::Url;

use super::GithubClient;
use crate::target::Target;

pub type Result<T> = std::result::Result<T, GithubError>;

/// Errors from the GitHub client. None of them ever carry the token.
#[derive(Debug, thiserror::Error)]
pub enum GithubError {
    #[error("GitHub returned {code}: {message}")]
    Status { code: u16, message: String },
    #[error("GitHub GraphQL error: {0}")]
    GraphQl(String),
    #[error("request to GitHub failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("cannot build request URL: {0}")]
    Url(#[from] url::ParseError),
    #[error("refusing to follow pagination link to another origin: {0}")]
    CrossOriginLink(String),
    #[error("unexpected GitHub response: {0}")]
    Malformed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullInfo {
    pub title: String,
    pub body: String,
    pub head_sha: String,
    pub base_sha: String,
    pub user_login: String,
    pub user_type: String,
    pub changed_files: u64,
    /// `additions + deletions`.
    pub changed_lines: u64,
    /// True when the head branch lives in a different repository (or it was deleted).
    pub head_repo_fork: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ChangedFile {
    #[serde(rename = "filename")]
    pub path: String,
    pub status: String,
    #[serde(default)]
    pub patch: Option<String>,
}

/// A top-level conversation comment on the PR (not an inline review comment).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueComment {
    pub id: u64,
    pub user_login: String,
    pub user_type: String,
    pub body: String,
    pub html_url: String,
}

#[derive(Deserialize)]
struct RawIssueComment {
    id: u64,
    user: Option<RawUser>,
    body: Option<String>,
    html_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewInfo {
    pub id: u64,
    pub user_id: u64,
    pub user_type: String,
    pub state: String,
    pub commit_id: String,
    pub body: String,
    pub html_url: String,
}

/// Wire shape of `POST /pulls/{n}/reviews`. Only keys GitHub expects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewPayload {
    pub commit_id: String,
    pub event: String,
    pub body: String,
    pub comments: Vec<ReviewCommentWire>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewCommentWire {
    pub path: String,
    pub line: u32,
    pub side: String,
    pub body: String,
}

#[derive(Deserialize)]
struct RawUser {
    login: Option<String>,
    id: Option<u64>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Deserialize)]
struct RawRepo {
    full_name: String,
}

#[derive(Deserialize)]
struct RawRef {
    sha: String,
    repo: Option<RawRepo>,
}

#[derive(Deserialize)]
struct RawPull {
    title: String,
    body: Option<String>,
    head: RawRef,
    base: RawRef,
    user: RawUser,
    changed_files: u64,
    additions: u64,
    deletions: u64,
}

#[derive(Deserialize)]
struct RawReview {
    id: u64,
    user: Option<RawUser>,
    state: String,
    commit_id: Option<String>,
    body: Option<String>,
    html_url: Option<String>,
}

impl From<RawReview> for ReviewInfo {
    fn from(r: RawReview) -> Self {
        let (user_id, user_type) = match r.user {
            Some(u) => (u.id.unwrap_or(0), u.kind.unwrap_or_default()),
            None => (0, String::new()),
        };
        ReviewInfo {
            id: r.id,
            user_id,
            user_type,
            state: r.state,
            commit_id: r.commit_id.unwrap_or_default(),
            body: r.body.unwrap_or_default(),
            html_url: r.html_url.unwrap_or_default(),
        }
    }
}

/// Hard cap on pages followed in one paginated call.
pub(crate) const MAX_PAGES: usize = 1000;

const JSON_ACCEPT: &str = "application/vnd.github+json";

/// Pulls `message` from GitHub's JSON error body, else a trimmed text body.
fn error_message(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body)
        && let Some(m) = v.get("message").and_then(|m| m.as_str())
    {
        return m.to_string();
    }
    body.chars().take(500).collect()
}

/// The `rel="next"` target of a `Link` header, if any.
fn next_link(resp: &Response) -> Option<String> {
    let value = resp.headers().get("link")?.to_str().ok()?;
    value.split(',').find_map(|part| {
        let (url, params) = part.split_once(';')?;
        if !params.contains("rel=\"next\"") {
            return None;
        }
        Some(
            url.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_string(),
        )
    })
}

impl GithubClient {
    /// Builds `{api_base}/{segments...}` with each segment percent-encoded.
    pub(crate) fn rest_url(&self, segments: &[&str]) -> Result<Url> {
        let mut url = self.api_base.clone();
        url.path_segments_mut()
            .map_err(|()| GithubError::Malformed("API base URL cannot be a base".into()))?
            .pop_if_empty()
            .extend(segments);
        Ok(url)
    }

    fn pull_url(&self, t: &Target, tail: &[&str]) -> Result<Url> {
        let number = t.number.to_string();
        let mut segs = vec![
            "repos",
            t.owner.as_str(),
            t.repo.as_str(),
            "pulls",
            number.as_str(),
        ];
        segs.extend_from_slice(tail);
        self.rest_url(&segs)
    }

    pub(crate) fn request(&self, method: Method, url: Url) -> RequestBuilder {
        self.request_accepting(method, url, JSON_ACCEPT)
    }

    fn request_accepting(&self, method: Method, url: Url, accept: &str) -> RequestBuilder {
        self.http
            .request(method, url)
            .bearer_auth(self.token())
            .header("Accept", accept)
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", concat!("hatbot/", env!("CARGO_PKG_VERSION")))
    }

    pub(crate) async fn send(&self, req: RequestBuilder) -> Result<Response> {
        let resp = req.send().await?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.text().await.unwrap_or_default();
        Err(GithubError::Status {
            code: status.as_u16(),
            message: error_message(&body),
        })
    }

    /// Follows `Link: rel="next"`, collecting every page. Next links must stay
    /// on the API origin so the token is never sent elsewhere.
    async fn paged<T: serde::de::DeserializeOwned>(&self, first: Url) -> Result<Vec<T>> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        seen.insert(first.to_string());
        let mut next = Some(first);
        while let Some(url) = next.take() {
            if seen.len() > MAX_PAGES {
                return Err(GithubError::Malformed(format!(
                    "pagination exceeded {MAX_PAGES} pages"
                )));
            }
            let resp = self.send(self.request(Method::GET, url)).await?;
            let link = next_link(&resp);
            out.extend(resp.json::<Vec<T>>().await?);
            if let Some(l) = link {
                let u = self.api_base.join(&l)?;
                if u.origin() != self.api_base.origin() {
                    return Err(GithubError::CrossOriginLink(l));
                }
                if !seen.insert(u.to_string()) {
                    return Err(GithubError::Malformed(format!(
                        "pagination repeat: next link {u} was already visited"
                    )));
                }
                next = Some(u);
            }
        }
        Ok(out)
    }

    pub async fn pull(&self, t: &Target) -> Result<PullInfo> {
        let url = self.pull_url(t, &[])?;
        let raw: RawPull = self
            .send(self.request(Method::GET, url))
            .await?
            .json()
            .await?;
        let head_repo_fork = match (&raw.head.repo, &raw.base.repo) {
            (Some(h), Some(b)) => h.full_name != b.full_name,
            _ => true,
        };
        Ok(PullInfo {
            title: raw.title,
            body: raw.body.unwrap_or_default(),
            head_sha: raw.head.sha,
            base_sha: raw.base.sha,
            user_login: raw.user.login.unwrap_or_default(),
            user_type: raw.user.kind.unwrap_or_default(),
            changed_files: raw.changed_files,
            changed_lines: raw.additions + raw.deletions,
            head_repo_fork,
        })
    }

    pub async fn diff(&self, t: &Target) -> Result<String> {
        let url = self.pull_url(t, &[])?;
        let req = self.request_accepting(Method::GET, url, "application/vnd.github.diff");
        Ok(self.send(req).await?.text().await?)
    }

    pub async fn files(&self, t: &Target) -> Result<Vec<ChangedFile>> {
        let mut url = self.pull_url(t, &["files"])?;
        url.query_pairs_mut().append_pair("per_page", "100");
        self.paged(url).await
    }

    /// File contents at `sha`; `None` when the file does not exist there.
    pub async fn file_at(&self, t: &Target, path: &str, sha: &str) -> Result<Option<String>> {
        let mut segs = vec!["repos", t.owner.as_str(), t.repo.as_str(), "contents"];
        segs.extend(path.split('/'));
        let mut url = self.rest_url(&segs)?;
        url.query_pairs_mut().append_pair("ref", sha);
        let req = self.request_accepting(Method::GET, url, "application/vnd.github.raw+json");
        match self.send(req).await {
            Ok(resp) => Ok(Some(resp.text().await?)),
            Err(GithubError::Status { code, .. }) if code == StatusCode::NOT_FOUND.as_u16() => {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    pub async fn issue_comments(&self, t: &Target) -> Result<Vec<IssueComment>> {
        let number = t.number.to_string();
        let mut url = self.rest_url(&[
            "repos",
            t.owner.as_str(),
            t.repo.as_str(),
            "issues",
            number.as_str(),
            "comments",
        ])?;
        url.query_pairs_mut().append_pair("per_page", "100");
        let raw: Vec<RawIssueComment> = self.paged(url).await?;
        Ok(raw
            .into_iter()
            .map(|c| {
                let (login, kind) = match c.user {
                    Some(u) => (u.login.unwrap_or_default(), u.kind.unwrap_or_default()),
                    None => (String::new(), String::new()),
                };
                IssueComment {
                    id: c.id,
                    user_login: login,
                    user_type: kind,
                    body: c.body.unwrap_or_default(),
                    html_url: c.html_url.unwrap_or_default(),
                }
            })
            .collect())
    }

    pub async fn reviews(&self, t: &Target) -> Result<Vec<ReviewInfo>> {
        let mut url = self.pull_url(t, &["reviews"])?;
        url.query_pairs_mut().append_pair("per_page", "100");
        let raw: Vec<RawReview> = self.paged(url).await?;
        Ok(raw.into_iter().map(Into::into).collect())
    }

    /// The numeric user id of the app's bot account (`<slug>[bot]`).
    pub async fn bot_user_id(&self, app_slug: &str) -> Result<u64> {
        #[derive(Deserialize)]
        struct Resp {
            id: u64,
        }
        let url = self.rest_url(&["users", &format!("{app_slug}[bot]")])?;
        let r: Resp = self
            .send(self.request(Method::GET, url))
            .await?
            .json()
            .await?;
        Ok(r.id)
    }

    pub async fn post_review(&self, t: &Target, payload: &ReviewPayload) -> Result<ReviewInfo> {
        let url = self.pull_url(t, &["reviews"])?;
        let raw: RawReview = self
            .send(self.request(Method::POST, url).json(payload))
            .await?
            .json()
            .await?;
        Ok(raw.into())
    }

    pub async fn delete_pending_review(&self, t: &Target, review_id: u64) -> Result<()> {
        let id = review_id.to_string();
        let url = self.pull_url(t, &["reviews", &id])?;
        self.send(self.request(Method::DELETE, url)).await?;
        Ok(())
    }

    pub async fn current_head_sha(&self, t: &Target) -> Result<String> {
        Ok(self.pull(t).await?.head_sha)
    }
}
