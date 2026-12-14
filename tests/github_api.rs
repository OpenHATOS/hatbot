use hatbot::github::GithubClient;
use hatbot::github::api::{GithubError, ReviewCommentWire, ReviewPayload};
use hatbot::target::Target;
use serde_json::json;
use url::Url;
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "ghs_supersecrettoken";

fn target() -> Target {
    "acme/app#7".parse().unwrap()
}

fn client(base: &str) -> GithubClient {
    GithubClient::new(reqwest::Client::new(), Url::parse(base).unwrap(), TOKEN)
}

fn review_json(id: u64) -> serde_json::Value {
    json!({
        "id": id, "user": {"id": 99, "type": "Bot"}, "state": "COMMENTED",
        "commit_id": "abc123", "body": "hi", "html_url": "https://x/r"
    })
}

#[tokio::test]
async fn pull_maps_head_sha_and_fork_flag() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "title": "T", "body": null,
            "head": {"sha": "h1", "repo": {"full_name": "forker/app"}},
            "base": {"sha": "b1", "repo": {"full_name": "acme/app"}},
            "user": {"login": "octo", "type": "User"},
            "changed_files": 3, "additions": 10, "deletions": 4
        })))
        .mount(&server)
        .await;
    let p = client(&format!("{}/", server.uri()))
        .pull(&target())
        .await
        .unwrap();
    assert_eq!(p.title, "T");
    assert_eq!(p.body, "");
    assert_eq!((p.head_sha.as_str(), p.base_sha.as_str()), ("h1", "b1"));
    assert_eq!(
        (p.user_login.as_str(), p.user_type.as_str()),
        ("octo", "User")
    );
    assert_eq!((p.changed_files, p.changed_lines), (3, 14));
    assert!(p.head_repo_fork);
}

#[tokio::test]
async fn same_repo_pull_is_not_fork() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "title": "T", "body": "b",
            "head": {"sha": "h1", "repo": {"full_name": "acme/app"}},
            "base": {"sha": "b1", "repo": {"full_name": "acme/app"}},
            "user": {"login": "octo", "type": "User"},
            "changed_files": 1, "additions": 1, "deletions": 0
        })))
        .mount(&server)
        .await;
    let p = client(&format!("{}/", server.uri()))
        .pull(&target())
        .await
        .unwrap();
    assert!(!p.head_repo_fork);
}

#[tokio::test]
async fn diff_sends_diff_accept_header() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7"))
        .and(header("accept", "application/vnd.github.diff"))
        .respond_with(ResponseTemplate::new(200).set_body_string("diff --git a b"))
        .mount(&server)
        .await;
    let d = client(&format!("{}/", server.uri()))
        .diff(&target())
        .await
        .unwrap();
    assert_eq!(d, "diff --git a b");
}

#[tokio::test]
async fn files_follow_pagination() {
    let server = MockServer::start().await;
    let next = format!(
        "<{}/repos/acme/app/pulls/7/files?page=2>; rel=\"next\"",
        server.uri()
    );
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7/files"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"filename": "b.rs", "status": "added"}
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Link", next.as_str())
                .set_body_json(json!([
                    {"filename": "a.rs", "status": "modified", "patch": "@@ -1 +1 @@"}
                ])),
        )
        .mount(&server)
        .await;
    let files = client(&format!("{}/", server.uri()))
        .files(&target())
        .await
        .unwrap();
    let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["a.rs", "b.rs"]);
    assert_eq!(files[0].patch.as_deref(), Some("@@ -1 +1 @@"));
    assert_eq!(files[1].patch, None);
}

#[tokio::test]
async fn reviews_follow_pagination() {
    let server = MockServer::start().await;
    let next = format!(
        "<{}/repos/acme/app/pulls/7/reviews?page=2>; rel=\"next\"",
        server.uri()
    );
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7/reviews"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([review_json(2)])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7/reviews"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Link", next.as_str())
                .set_body_json(json!([review_json(1)])),
        )
        .mount(&server)
        .await;
    let rs = client(&format!("{}/", server.uri()))
        .reviews(&target())
        .await
        .unwrap();
    assert_eq!(rs.iter().map(|r| r.id).collect::<Vec<_>>(), [1, 2]);
    assert_eq!((rs[0].user_id, rs[0].user_type.as_str()), (99, "Bot"));
}

#[tokio::test]
async fn pagination_refuses_cross_origin_next_link() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Link", "<https://evil.example/x>; rel=\"next\"")
                .set_body_json(json!([])),
        )
        .mount(&server)
        .await;
    let err = client(&format!("{}/", server.uri()))
        .files(&target())
        .await
        .unwrap_err();
    assert!(matches!(err, GithubError::CrossOriginLink(_)), "{err:?}");
}

#[tokio::test]
async fn file_at_returns_content_and_none_on_404() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/contents/src/a%20b.rs"))
        .and(query_param("ref", "sha1"))
        .and(header("accept", "application/vnd.github.raw+json"))
        .respond_with(ResponseTemplate::new(200).set_body_string("fn main() {}"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/contents/gone.rs"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"message": "Not Found"})))
        .mount(&server)
        .await;
    let c = client(&format!("{}/", server.uri()));
    assert_eq!(
        c.file_at(&target(), "src/a b.rs", "sha1")
            .await
            .unwrap()
            .as_deref(),
        Some("fn main() {}")
    );
    assert_eq!(c.file_at(&target(), "gone.rs", "sha1").await.unwrap(), None);
}

fn threads_page(
    has_next: bool,
    cursor: Option<&str>,
    nodes: serde_json::Value,
) -> serde_json::Value {
    json!({"data": {"repository": {"pullRequest": {"reviewThreads": {
        "pageInfo": {"hasNextPage": has_next, "endCursor": cursor},
        "nodes": nodes
    }}}}})
}

#[tokio::test]
async fn review_threads_map_resolved_and_outdated() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(threads_page(
            false,
            None,
            json!([
                {"isResolved": true, "isOutdated": false, "path": "a.rs", "line": 5,
                 "comments": {"nodes": [{"body": "one"}, {"body": "two"}]}},
                {"isResolved": false, "isOutdated": true, "path": "b.rs", "line": null,
                 "comments": {"nodes": [{"body": "three"}]}}
            ]),
        )))
        .mount(&server)
        .await;
    let ts = client(&format!("{}/", server.uri()))
        .review_threads(&target())
        .await
        .unwrap();
    assert_eq!(ts.len(), 2);
    assert_eq!(ts[0].path, "a.rs");
    assert_eq!(ts[0].line, Some(5));
    assert!(ts[0].is_resolved && !ts[0].is_outdated);
    assert_eq!(ts[0].comments, ["one", "two"]);
    assert!(!ts[1].is_resolved && ts[1].is_outdated);
    assert_eq!(ts[1].line, None);
}

#[tokio::test]
async fn review_threads_page_on_has_next_page() {
    let server = MockServer::start().await;
    let node = |p: &str| {
        json!({"isResolved": false, "isOutdated": false, "path": p, "line": 1,
                                "comments": {"nodes": []}})
    };
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(wiremock::matchers::body_string_contains(
            "\"cursor\":\"c1\"",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(threads_page(
            false,
            None,
            json!([node("two.rs")]),
        )))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(threads_page(
            true,
            Some("c1"),
            json!([node("one.rs")]),
        )))
        .mount(&server)
        .await;
    let ts = client(&format!("{}/", server.uri()))
        .review_threads(&target())
        .await
        .unwrap();
    assert_eq!(
        ts.iter().map(|t| t.path.as_str()).collect::<Vec<_>>(),
        ["one.rs", "two.rs"]
    );
}

#[tokio::test]
async fn graphql_endpoint_for_ghes_and_dotcom_forms() {
    use hatbot::github::graphql_url;
    let u = |s: &str| Url::parse(s).unwrap();
    assert_eq!(
        graphql_url(&u("https://api.github.com/")).as_str(),
        "https://api.github.com/graphql"
    );
    assert_eq!(
        graphql_url(&u("https://ghe.example.com/api/v3/")).as_str(),
        "https://ghe.example.com/api/graphql"
    );
}

#[tokio::test]
async fn ghes_prefixed_base_without_trailing_slash_is_normalised() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v3/repos/acme/app/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "title": "T", "body": "b",
            "head": {"sha": "h1", "repo": {"full_name": "acme/app"}},
            "base": {"sha": "b1", "repo": {"full_name": "acme/app"}},
            "user": {"login": "octo", "type": "User"},
            "changed_files": 1, "additions": 1, "deletions": 0
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(threads_page(
            false,
            None,
            json!([]),
        )))
        .expect(1)
        .mount(&server)
        .await;
    // No trailing slash: must not drop the `v3` segment.
    let c = client(&format!("{}/api/v3", server.uri()));
    c.pull(&target()).await.unwrap();
    assert!(c.review_threads(&target()).await.unwrap().is_empty());
}

#[tokio::test]
async fn owner_and_repo_are_percent_encoded_in_paths() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/my%20org/we%2Fird/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_string("D"))
        .expect(1)
        .mount(&server)
        .await;
    let t = Target {
        host: None,
        owner: "my org".into(),
        repo: "we/ird".into(),
        number: 7,
    };
    assert_eq!(
        client(&format!("{}/", server.uri()))
            .diff(&t)
            .await
            .unwrap(),
        "D"
    );
}

#[tokio::test]
async fn bot_user_id_looks_up_slug_bot_user() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users/hatbot[bot]"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 4242})))
        .mount(&server)
        .await;
    assert_eq!(
        client(&format!("{}/", server.uri()))
            .bot_user_id("hatbot")
            .await
            .unwrap(),
        4242
    );
}

#[tokio::test]
async fn post_review_sends_commit_id_and_comments() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/pulls/7/reviews"))
        .and(body_json(json!({
            "commit_id": "abc123", "event": "COMMENT", "body": "summary",
            "comments": [{"path": "a.rs", "line": 3, "side": "RIGHT", "body": "nit"}]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(review_json(555)))
        .expect(1)
        .mount(&server)
        .await;
    let payload = ReviewPayload {
        commit_id: "abc123".into(),
        event: "COMMENT".into(),
        body: "summary".into(),
        comments: vec![ReviewCommentWire {
            path: "a.rs".into(),
            line: 3,
            side: "RIGHT".into(),
            body: "nit".into(),
        }],
    };
    let r = client(&format!("{}/", server.uri()))
        .post_review(&target(), &payload)
        .await
        .unwrap();
    assert_eq!((r.id, r.commit_id.as_str()), (555, "abc123"));
}

#[tokio::test]
async fn delete_pending_review_and_current_head_sha() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path("/repos/acme/app/pulls/7/reviews/12"))
        .respond_with(ResponseTemplate::new(200).set_body_json(review_json(12)))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "title": "T", "body": "b",
            "head": {"sha": "newsha", "repo": null},
            "base": {"sha": "b1", "repo": {"full_name": "acme/app"}},
            "user": {"login": "octo", "type": "User"},
            "changed_files": 1, "additions": 1, "deletions": 0
        })))
        .mount(&server)
        .await;
    let c = client(&format!("{}/", server.uri()));
    c.delete_pending_review(&target(), 12).await.unwrap();
    assert_eq!(c.current_head_sha(&target()).await.unwrap(), "newsha");
}

#[tokio::test]
async fn error_message_is_surfaced_without_token() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/pulls/7/reviews"))
        .respond_with(
            ResponseTemplate::new(422)
                .set_body_json(json!({"message": "Unprocessable: line must be part of the diff"})),
        )
        .mount(&server)
        .await;
    let payload = ReviewPayload {
        commit_id: "c".into(),
        event: "COMMENT".into(),
        body: String::new(),
        comments: vec![],
    };
    let c = client(&format!("{}/", server.uri()));
    let err = c.post_review(&target(), &payload).await.unwrap_err();
    match &err {
        GithubError::Status { code, message } => {
            assert_eq!(*code, 422);
            assert_eq!(message, "Unprocessable: line must be part of the diff");
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(!format!("{err:?}").contains("ghs_"));
    assert!(!err.to_string().contains("ghs_"));
    assert!(!format!("{c:?}").contains("ghs_"));
}

#[tokio::test]
async fn repeating_next_link_is_an_error_and_bounded() {
    let server = MockServer::start().await;
    let next = format!(
        "<{}/repos/acme/app/pulls/7/files?page=2>; rel=\"next\"",
        server.uri()
    );
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Link", next.as_str())
                .set_body_json(json!([{"filename": "a.rs", "status": "modified"}])),
        )
        .expect(2)
        .mount(&server)
        .await;
    let err = client(&format!("{}/", server.uri()))
        .files(&target())
        .await
        .unwrap_err();
    assert!(
        matches!(&err, GithubError::Malformed(m) if m.contains("repeat")),
        "{err:?}"
    );
}

#[tokio::test]
async fn repeating_graphql_cursor_is_an_error_and_bounded() {
    let server = MockServer::start().await;
    let node = json!({"isResolved": false, "isOutdated": false, "path": "a.rs", "line": 1,
                      "comments": {"nodes": []}});
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(threads_page(
            true,
            Some("c1"),
            json!([node]),
        )))
        .expect(2)
        .mount(&server)
        .await;
    let err = client(&format!("{}/", server.uri()))
        .review_threads(&target())
        .await
        .unwrap_err();
    assert!(
        matches!(&err, GithubError::Malformed(m) if m.contains("repeat")),
        "{err:?}"
    );
}

#[tokio::test]
async fn issue_comments_follow_pagination() {
    let server = MockServer::start().await;
    let next = format!(
        "<{}/repos/acme/app/issues/7/comments?page=2>; rel=\"next\"",
        server.uri()
    );
    let comment = |id: u64, body: &str| {
        json!({"id": id, "body": body, "html_url": format!("https://x/c/{id}"),
        "user": {"login": "octo", "id": 5, "type": "User"}})
    };
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues/7/comments"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([comment(2, "second")])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues/7/comments"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Link", next.as_str())
                .set_body_json(json!([comment(1, "first")])),
        )
        .mount(&server)
        .await;
    let cs = client(&format!("{}/", server.uri()))
        .issue_comments(&target())
        .await
        .unwrap();
    assert_eq!(
        cs.iter().map(|c| c.body.as_str()).collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert_eq!(
        (cs[0].user_login.as_str(), cs[0].user_type.as_str()),
        ("octo", "User")
    );
}
