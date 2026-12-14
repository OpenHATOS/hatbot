pub mod api;
pub mod auth;
pub mod graphql;

use std::fmt;

use url::Url;

pub use api::{
    ChangedFile, GithubError, IssueComment, PullInfo, ReviewCommentWire, ReviewInfo, ReviewPayload,
};
pub use graphql::ThreadInfo;

/// A GitHub REST and GraphQL client bound to one installation token.
pub struct GithubClient {
    pub(crate) http: reqwest::Client,
    /// Always ends in `/` so `Url` path joins keep any prefix such as `/api/v3`.
    pub(crate) api_base: Url,
    token: String,
}

impl fmt::Debug for GithubClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubClient")
            .field("api_base", &self.api_base.as_str())
            .field("token", &"[redacted]")
            .finish()
    }
}

impl GithubClient {
    /// `api_base` is normalised to end in `/` if it does not already.
    pub fn new(http: reqwest::Client, mut api_base: Url, token: impl Into<String>) -> Self {
        if !api_base.path().ends_with('/') {
            let p = format!("{}/", api_base.path());
            api_base.set_path(&p);
        }
        Self {
            http,
            api_base,
            token: token.into(),
        }
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }
}

/// The GraphQL endpoint for a REST `api_base`. On GHES the REST base is
/// `https://host/api/v3/` and GraphQL is `https://host/api/graphql`; on
/// github.com it is `https://api.github.com/` and `.../graphql`.
pub fn graphql_url(api_base: &Url) -> Url {
    let mut url = api_base.clone();
    let path = url.path().to_string();
    let new_path = match path.strip_suffix("/api/v3/") {
        Some(prefix) => format!("{prefix}/api/graphql"),
        None => format!(
            "{}graphql",
            if path.ends_with('/') {
                path
            } else {
                format!("{path}/")
            }
        ),
    };
    url.set_path(&new_path);
    url
}
