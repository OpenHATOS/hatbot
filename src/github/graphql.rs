//! GraphQL: review threads, which REST cannot report resolved/outdated for.

use reqwest::Method;
use serde::Deserialize;
use serde_json::json;

use super::api::{GithubError, Result};
use super::{GithubClient, graphql_url};
use crate::target::Target;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadInfo {
    pub path: String,
    pub line: Option<u32>,
    pub is_resolved: bool,
    pub is_outdated: bool,
    pub comments: Vec<String>,
}

const QUERY: &str = "query($owner: String!, $name: String!, $number: Int!, $cursor: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100, after: $cursor) {
        pageInfo { hasNextPage endCursor }
        nodes {
          isResolved
          isOutdated
          path
          line
          comments(first: 100) { nodes { body } }
        }
      }
    }
  }
}";

#[derive(Deserialize)]
struct Envelope {
    data: Option<Data>,
    errors: Option<Vec<GqlError>>,
}
#[derive(Deserialize)]
struct GqlError {
    message: String,
}
#[derive(Deserialize)]
struct Data {
    repository: Option<Repo>,
}
#[derive(Deserialize)]
struct Repo {
    #[serde(rename = "pullRequest")]
    pull_request: Option<Pr>,
}
#[derive(Deserialize)]
struct Pr {
    #[serde(rename = "reviewThreads")]
    review_threads: Threads,
}
#[derive(Deserialize)]
struct Threads {
    #[serde(rename = "pageInfo")]
    page_info: PageInfo,
    nodes: Vec<Node>,
}
#[derive(Deserialize)]
struct PageInfo {
    #[serde(rename = "hasNextPage")]
    has_next_page: bool,
    #[serde(rename = "endCursor")]
    end_cursor: Option<String>,
}
#[derive(Deserialize)]
struct Node {
    #[serde(rename = "isResolved")]
    is_resolved: bool,
    #[serde(rename = "isOutdated")]
    is_outdated: bool,
    path: String,
    line: Option<u32>,
    comments: Comments,
}
#[derive(Deserialize)]
struct Comments {
    nodes: Vec<Comment>,
}
#[derive(Deserialize)]
struct Comment {
    body: String,
}

impl GithubClient {
    pub async fn review_threads(&self, t: &Target) -> Result<Vec<ThreadInfo>> {
        let endpoint = graphql_url(&self.api_base);
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        loop {
            if seen.len() >= super::api::MAX_PAGES {
                return Err(GithubError::Malformed(format!(
                    "review thread pagination exceeded {} pages",
                    super::api::MAX_PAGES
                )));
            }
            let body = json!({
                "query": QUERY,
                "variables": {
                    "owner": t.owner, "name": t.repo,
                    "number": t.number, "cursor": cursor,
                },
            });
            let env: Envelope = self
                .send(self.request(Method::POST, endpoint.clone()).json(&body))
                .await?
                .json()
                .await?;
            if let Some(errs) = env.errors.filter(|e| !e.is_empty()) {
                let msg: Vec<_> = errs.into_iter().map(|e| e.message).collect();
                return Err(GithubError::GraphQl(msg.join("; ")));
            }
            let threads = env
                .data
                .and_then(|d| d.repository)
                .and_then(|r| r.pull_request)
                .ok_or_else(|| {
                    GithubError::Malformed("pull request not found in GraphQL response".into())
                })?
                .review_threads;
            out.extend(threads.nodes.into_iter().map(|n| ThreadInfo {
                path: n.path,
                line: n.line,
                is_resolved: n.is_resolved,
                is_outdated: n.is_outdated,
                comments: n.comments.nodes.into_iter().map(|c| c.body).collect(),
            }));
            match (
                threads.page_info.has_next_page,
                threads.page_info.end_cursor,
            ) {
                (true, Some(c)) => {
                    if !seen.insert(c.clone()) {
                        return Err(GithubError::Malformed(format!(
                            "review thread pagination repeat: cursor {c} was already visited"
                        )));
                    }
                    cursor = Some(c);
                }
                _ => break,
            }
        }
        Ok(out)
    }
}
