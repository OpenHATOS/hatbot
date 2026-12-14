//! GitHub App authentication: a short-lived JWT exchanged for an installation
//! token. The token lives in memory only and never prints its value.

use std::fmt;
use std::path::{Path, PathBuf};

use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("invalid app private key: {0}")]
    Key(jsonwebtoken::errors::Error),
    #[error("cannot sign app JWT: {0}")]
    Sign(jsonwebtoken::errors::Error),
    #[error("cannot read CA bundle {}: {source}", path.display())]
    CaBundleIo {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid CA bundle {}: {source}", path.display())]
    CaBundle {
        path: PathBuf,
        source: reqwest::Error,
    },
    #[error("cannot build request URL: {0}")]
    Url(#[from] url::ParseError),
    #[error("request to GitHub failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("GitHub returned {status} for {url}")]
    Status { status: u16, url: String },
}

/// An installation access token. Debug output is always `[redacted]`.
pub struct InstallationToken(String);

impl fmt::Debug for InstallationToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl InstallationToken {
    /// The raw token, for building an `Authorization` header only.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// JWT claims. Nothing but `iss`, `iat` and `exp` is ever sent.
#[derive(Serialize)]
struct Claims {
    iss: String,
    iat: i64,
    exp: i64,
}

/// Signs an RS256 app JWT. `iat` is backdated 60s for clock skew; `exp` is 9
/// minutes out (GitHub's limit is 10).
pub fn app_jwt(app_id: u64, key_pem: &[u8], now: i64) -> Result<String, AuthError> {
    let key = EncodingKey::from_rsa_pem(key_pem).map_err(AuthError::Key)?;
    let claims = Claims {
        iss: app_id.to_string(),
        iat: now - 60,
        exp: now + 9 * 60,
    };
    encode(&Header::new(Algorithm::RS256), &claims, &key).map_err(AuthError::Sign)
}

/// Builds the HTTP client, trusting the host's extra CA bundle when given.
pub fn build_client(ca_bundle: Option<&Path>) -> Result<reqwest::Client, AuthError> {
    // GitHub rejects requests without a User-Agent with 403, including the
    // installation token exchange, so every client sets one.
    let mut builder =
        reqwest::Client::builder().user_agent(concat!("hatbot/", env!("CARGO_PKG_VERSION")));
    if let Some(path) = ca_bundle {
        let pem = std::fs::read(path).map_err(|source| AuthError::CaBundleIo {
            path: path.to_path_buf(),
            source,
        })?;
        let certs =
            reqwest::Certificate::from_pem_bundle(&pem).map_err(|source| AuthError::CaBundle {
                path: path.to_path_buf(),
                source,
            })?;
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    Ok(builder.build()?)
}

fn request(
    http: &reqwest::Client,
    method: reqwest::Method,
    url: Url,
    jwt: &str,
) -> reqwest::RequestBuilder {
    http.request(method, url)
        .bearer_auth(jwt)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
}

async fn send(req: reqwest::RequestBuilder) -> Result<reqwest::Response, AuthError> {
    let resp = req.send().await?;
    if !resp.status().is_success() {
        return Err(AuthError::Status {
            status: resp.status().as_u16(),
            url: resp.url().to_string(),
        });
    }
    Ok(resp)
}

/// `api_base` must end in `/` so `Url::join` keeps any path prefix.
pub async fn installation_token(
    http: &reqwest::Client,
    api_base: &Url,
    jwt: &str,
    installation_id: u64,
    repo: &str,
) -> Result<InstallationToken, AuthError> {
    #[derive(Deserialize)]
    struct Resp {
        token: String,
    }
    let url = api_base.join(&format!(
        "app/installations/{installation_id}/access_tokens"
    ))?;
    // Scope the token to this one repository and the permissions a review needs.
    let body = serde_json::json!({
        "repositories": [repo],
        "permissions": {"pull_requests": "write", "contents": "read", "metadata": "read"},
    });
    let resp: Resp = send(request(http, reqwest::Method::POST, url, jwt).json(&body))
        .await?
        .json()
        .await?;
    Ok(InstallationToken(resp.token))
}

pub async fn installation_for_repo(
    http: &reqwest::Client,
    api_base: &Url,
    jwt: &str,
    owner: &str,
    repo: &str,
) -> Result<u64, AuthError> {
    #[derive(Deserialize)]
    struct Resp {
        id: u64,
    }
    let url = api_base.join(&format!("repos/{owner}/{repo}/installation"))?;
    let resp: Resp = send(request(http, reqwest::Method::GET, url, jwt))
        .await?
        .json()
        .await?;
    Ok(resp.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const KEY: &[u8] = include_bytes!("../../tests/fixtures/app-test.pem");

    #[test]
    fn jwt_claims_have_app_issuer_and_short_lifetime() {
        use rsa_pub::public_pem;
        let jwt = app_jwt(123, KEY, 1_000_000).unwrap();
        assert_eq!(decode_header(&jwt).unwrap().alg, Algorithm::RS256);
        let mut v = Validation::new(Algorithm::RS256);
        v.validate_exp = false;
        v.required_spec_claims.clear();
        let data = decode::<serde_json::Value>(
            &jwt,
            &DecodingKey::from_rsa_pem(public_pem().as_bytes()).unwrap(),
            &v,
        )
        .unwrap();
        let c = data.claims.as_object().unwrap();
        assert_eq!(c.len(), 3);
        assert_eq!(c["iss"], "123");
        assert_eq!(c["iat"], 1_000_000 - 60);
        assert_eq!(c["exp"], 1_000_000 + 540);
    }

    /// Derives the public half of the test key with the openssl CLI.
    mod rsa_pub {
        pub fn public_pem() -> String {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/app-test.pem");
            let out = std::process::Command::new("openssl")
                .args(["pkey", "-in", path, "-pubout"])
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap()
        }
    }

    #[test]
    fn installation_token_debug_is_redacted() {
        let t = InstallationToken("ghs_secret".into());
        assert!(!format!("{t:?}").contains("ghs_secret"));
        assert_eq!(format!("{t:?}"), "[redacted]");
    }

    #[tokio::test]
    async fn token_exchange_posts_to_installation_endpoint() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/app/installations/55/access_tokens"))
            .and(header("authorization", "Bearer the.jwt"))
            .and(header("x-github-api-version", "2022-11-28"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "repositories": ["app"],
                "permissions": {"pull_requests": "write", "contents": "read", "metadata": "read"}
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"token": "ghs_x"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let base = Url::parse(&format!("{}/", server.uri())).unwrap();
        let t = installation_token(&reqwest::Client::new(), &base, "the.jwt", 55, "app")
            .await
            .unwrap();
        assert_eq!(t.expose(), "ghs_x");
    }

    #[tokio::test]
    async fn installation_lookup_uses_repo_path() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/installation"))
            .and(header("authorization", "Bearer the.jwt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 55})))
            .expect(1)
            .mount(&server)
            .await;
        let base = Url::parse(&format!("{}/", server.uri())).unwrap();
        let id = installation_for_repo(&reqwest::Client::new(), &base, "the.jwt", "acme", "app")
            .await
            .unwrap();
        assert_eq!(id, 55);
    }
}
