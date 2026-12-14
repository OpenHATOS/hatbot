use hatbot::github::GithubClient;
use hatbot::post::{PostError, PostOutcome, RunRecord, publish};
use hatbot::review::{DropReason, Dropped, Event, InlineComment, Side, Validated, build_payload};
use hatbot::store::{NewRun, RunStatus, Store};
use hatbot::target::Target;
use serde_json::json;
use url::Url;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const HEAD: &str = "head1";
const BOT_ID: u64 = 4242;

fn target() -> Target {
    "acme/app#7".parse().unwrap()
}

fn client(server: &MockServer) -> GithubClient {
    GithubClient::new(
        reqwest::Client::new(),
        Url::parse(&format!("{}/", server.uri())).unwrap(),
        "tok",
    )
}

fn validated() -> Validated {
    Validated {
        payload_comments: vec![InlineComment {
            path: "src/a.rs".into(),
            line: 3,
            side: Side::Right,
            body: "use a loop".into(),
        }],
        extra_notes: vec![],
        dropped: vec![],
    }
}

fn setup() -> (Store, RunRecord) {
    let store = Store::open_in_memory().unwrap();
    let id = store
        .insert_run(&NewRun {
            host: "github.com".into(),
            owner: "acme".into(),
            repo: "app".into(),
            pr: 7,
            head_sha: HEAD.into(),
            finder_model: "m".into(),
            reviewer_model: None,
            run_dir: "/tmp/r".into(),
        })
        .unwrap();
    (
        store,
        RunRecord {
            id,
            host: "github.com".into(),
            head_sha: HEAD.into(),
        },
    )
}

async fn mock_head(server: &MockServer, sha: &str) {
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "title": "T", "body": "", "head": {"sha": sha, "repo": {"full_name": "acme/app"}},
            "base": {"sha": "b", "repo": {"full_name": "acme/app"}},
            "user": {"login": "o", "type": "User"},
            "changed_files": 1, "additions": 1, "deletions": 0
        })))
        .mount(server)
        .await;
}

async fn mock_bot(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/users/app[bot]"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": BOT_ID})))
        .mount(server)
        .await;
}

fn review(id: u64, user: u64, kind: &str, state: &str, commit: &str) -> serde_json::Value {
    json!({"id": id, "user": {"id": user, "type": kind}, "state": state,
           "commit_id": commit, "body": "", "html_url": format!("https://x/r/{id}")})
}

async fn mock_reviews(server: &MockServer, reviews: Vec<serde_json::Value>) {
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(reviews))
        .mount(server)
        .await;
}

async fn mock_post(server: &MockServer, expect: u64) {
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/pulls/7/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(review(
            500,
            BOT_ID,
            "Bot",
            "COMMENTED",
            HEAD,
        )))
        .expect(expect)
        .mount(server)
        .await;
}

async fn go(
    server: &MockServer,
    store: &Store,
    run: &RunRecord,
    dry: bool,
    force: bool,
) -> Result<PostOutcome, PostError> {
    publish(
        &client(server),
        store,
        &target(),
        run,
        validated(),
        Event::Comment,
        "Looks fine",
        Some("app"),
        dry,
        force,
    )
    .await
}

#[tokio::test]
async fn stale_head_posts_nothing() {
    let server = MockServer::start().await;
    mock_head(&server, "newer").await;
    mock_post(&server, 0).await;
    let (store, run) = setup();
    let out = go(&server, &store, &run, false, false).await.unwrap();
    assert!(
        matches!(out, PostOutcome::Stale { ref old, ref new } if old == HEAD && new == "newer")
    );
}

#[tokio::test]
async fn existing_app_review_for_head_skips_unless_forced() {
    let server = MockServer::start().await;
    mock_head(&server, HEAD).await;
    mock_bot(&server).await;
    mock_reviews(&server, vec![review(9, BOT_ID, "Bot", "COMMENTED", HEAD)]).await;
    mock_post(&server, 0).await;
    let (store, run) = setup();
    let out = go(&server, &store, &run, false, false).await.unwrap();
    assert!(matches!(out, PostOutcome::SkippedDuplicate { ref url } if url == "https://x/r/9"));
}

#[tokio::test]
async fn store_record_of_reviewed_head_skips() {
    let server = MockServer::start().await;
    mock_head(&server, HEAD).await;
    mock_bot(&server).await;
    mock_reviews(&server, vec![]).await;
    mock_post(&server, 0).await;
    let (store, run) = setup();
    store
        .set_run_status(run.id, RunStatus::Posted, None)
        .unwrap();
    let out = go(&server, &store, &run, false, false).await.unwrap();
    assert!(matches!(out, PostOutcome::SkippedDuplicate { .. }));
}

#[tokio::test]
async fn force_posts_even_when_already_reviewed() {
    let server = MockServer::start().await;
    mock_head(&server, HEAD).await;
    mock_bot(&server).await;
    mock_reviews(&server, vec![review(9, BOT_ID, "Bot", "COMMENTED", HEAD)]).await;
    mock_post(&server, 1).await;
    let (store, run) = setup();
    let out = go(&server, &store, &run, false, true).await.unwrap();
    assert!(matches!(out, PostOutcome::Posted { ref url } if url == "https://x/r/500"));
}

#[tokio::test]
async fn other_users_review_is_not_a_duplicate() {
    let server = MockServer::start().await;
    mock_head(&server, HEAD).await;
    mock_bot(&server).await;
    mock_reviews(
        &server,
        vec![
            review(1, 1, "User", "COMMENTED", HEAD),
            review(2, 77, "Bot", "COMMENTED", HEAD),
        ],
    )
    .await;
    mock_post(&server, 1).await;
    let (store, run) = setup();
    let out = go(&server, &store, &run, false, false).await.unwrap();
    assert!(matches!(out, PostOutcome::Posted { .. }));
}

#[tokio::test]
async fn pending_review_from_failed_run_is_deleted_before_post() {
    let server = MockServer::start().await;
    mock_head(&server, HEAD).await;
    mock_bot(&server).await;
    mock_reviews(
        &server,
        vec![
            review(31, BOT_ID, "Bot", "PENDING", "old"),
            review(32, 1, "User", "PENDING", "old"),
            review(33, BOT_ID, "Bot", "COMMENTED", "old"),
        ],
    )
    .await;
    Mock::given(method("DELETE"))
        .and(path("/repos/acme/app/pulls/7/reviews/31"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/repos/acme/app/pulls/7/reviews/32"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/repos/acme/app/pulls/7/reviews/33"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    mock_post(&server, 1).await;
    let (store, run) = setup();
    let out = go(&server, &store, &run, false, false).await.unwrap();
    assert!(matches!(out, PostOutcome::Posted { .. }));
}

#[tokio::test]
async fn posted_comment_hashes_are_recorded() {
    let server = MockServer::start().await;
    mock_head(&server, HEAD).await;
    mock_bot(&server).await;
    mock_reviews(&server, vec![]).await;
    mock_post(&server, 1).await;
    let (store, run) = setup();
    go(&server, &store, &run, false, false).await.unwrap();
    let key = hatbot::store::CommentKey {
        host: "github.com".into(),
        owner: "acme".into(),
        repo: "app".into(),
        pr: 7,
        path: "src/a.rs".into(),
        line: Some(3),
    };
    let hash = hatbot::post::body_sha256("use a loop");
    assert_eq!(hash.len(), 64);
    assert!(store.posted_comment_exists(&key, &hash).unwrap());
    assert_eq!(
        store
            .find_reviewed_head("github.com", "acme", "app", 7, HEAD)
            .unwrap(),
        Some(run.id)
    );
}

#[tokio::test]
async fn failed_post_records_nothing() {
    let server = MockServer::start().await;
    mock_head(&server, HEAD).await;
    mock_bot(&server).await;
    mock_reviews(&server, vec![]).await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/pulls/7/reviews"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({"message": "bad"})))
        .mount(&server)
        .await;
    let (store, run) = setup();
    assert!(go(&server, &store, &run, false, false).await.is_err());
    assert_eq!(
        store
            .find_reviewed_head("github.com", "acme", "app", 7, HEAD)
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn dry_run_returns_payload_and_posts_nothing() {
    let server = MockServer::start().await;
    mock_head(&server, HEAD).await;
    mock_post(&server, 0).await;
    let (store, run) = setup();
    let out = go(&server, &store, &run, true, false).await.unwrap();
    match out {
        PostOutcome::DryRun(p) => {
            assert_eq!(p.commit_id, HEAD);
            assert_eq!(p.event, "COMMENT");
            assert_eq!(p.comments.len(), 1);
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn missing_app_slug_is_an_error_naming_the_field() {
    let server = MockServer::start().await;
    mock_head(&server, HEAD).await;
    mock_post(&server, 0).await;
    let (store, run) = setup();
    let err = publish(
        &client(&server),
        &store,
        &target(),
        &run,
        validated(),
        Event::Comment,
        "s",
        None,
        false,
        false,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, PostError::MissingAppSlug));
    assert!(err.to_string().contains("app_slug"));
}

#[test]
fn payload_serialises_event_and_comment_shape() {
    let mut v = validated();
    v.extra_notes = vec!["note one".into()];
    v.dropped = vec![Dropped {
        finding: "SECRET DROPPED TEXT".into(),
        reason: DropReason::LowConfidence,
    }];
    let p = build_payload(&v, Event::RequestChanges, HEAD, "Summary here");
    let j = serde_json::to_value(&p).unwrap();
    assert_eq!(j["event"], "REQUEST_CHANGES");
    assert_eq!(j["commit_id"], HEAD);
    let body = j["body"].as_str().unwrap();
    assert!(body.starts_with("Summary here"));
    assert!(body.contains("Other notes"));
    assert!(body.contains("note one"));
    assert!(!body.contains("SECRET DROPPED TEXT"));
    let c = &j["comments"][0];
    assert_eq!(c["path"], "src/a.rs");
    assert_eq!(c["line"], 3);
    assert_eq!(c["side"], "RIGHT");
    assert_eq!(c["body"], "use a loop");
}

#[test]
fn body_without_notes_is_just_the_summary() {
    let p = build_payload(&validated(), Event::Comment, HEAD, "Only summary");
    assert_eq!(p.body, "Only summary");
}

#[tokio::test]
async fn github_error_during_post_marks_run_failed() {
    let server = MockServer::start().await;
    mock_head(&server, HEAD).await;
    mock_bot(&server).await;
    mock_reviews(&server, vec![]).await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/pulls/7/reviews"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({"message": "bad"})))
        .mount(&server)
        .await;
    let (store, run) = setup();
    assert!(go(&server, &store, &run, false, false).await.is_err());
    assert_eq!(store.run_status(run.id).unwrap(), "failed");
}

#[tokio::test]
async fn missing_slug_marks_run_failed() {
    let server = MockServer::start().await;
    mock_head(&server, HEAD).await;
    let (store, run) = setup();
    let r = publish(
        &client(&server),
        &store,
        &target(),
        &run,
        validated(),
        Event::Comment,
        "s",
        None,
        false,
        false,
    )
    .await;
    assert!(matches!(r, Err(PostError::MissingAppSlug)));
    assert_eq!(store.run_status(run.id).unwrap(), "failed");
}

#[tokio::test]
async fn posted_body_carries_head_event_and_comment_shape() {
    let server = MockServer::start().await;
    mock_head(&server, HEAD).await;
    mock_bot(&server).await;
    mock_reviews(&server, vec![]).await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/pulls/7/reviews"))
        .and(body_partial_json(json!({
            "commit_id": HEAD,
            "event": "COMMENT",
            "body": "Looks fine",
            "comments": [{"path": "src/a.rs", "line": 3, "side": "RIGHT", "body": "use a loop"}]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(review(
            500,
            BOT_ID,
            "Bot",
            "COMMENTED",
            HEAD,
        )))
        .expect(1)
        .mount(&server)
        .await;
    let (store, run) = setup();
    let out = go(&server, &store, &run, false, false).await.unwrap();
    assert!(matches!(out, PostOutcome::Posted { .. }));
}

#[tokio::test]
async fn human_review_with_bot_id_is_not_the_bots() {
    let server = MockServer::start().await;
    mock_head(&server, HEAD).await;
    mock_bot(&server).await;
    mock_reviews(
        &server,
        vec![
            review(41, BOT_ID, "User", "COMMENTED", HEAD),
            review(42, BOT_ID, "User", "PENDING", "old"),
        ],
    )
    .await;
    Mock::given(method("DELETE"))
        .and(path("/repos/acme/app/pulls/7/reviews/42"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    mock_post(&server, 1).await;
    let (store, run) = setup();
    let out = go(&server, &store, &run, false, false).await.unwrap();
    assert!(matches!(out, PostOutcome::Posted { .. }));
}

#[tokio::test]
async fn store_error_after_a_2xx_post_warns_but_does_not_fail_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("h.db");
    let store = Store::open(&db).unwrap();
    let id = store
        .insert_run(&NewRun {
            host: "github.com".into(),
            owner: "acme".into(),
            repo: "app".into(),
            pr: 7,
            head_sha: HEAD.into(),
            finder_model: "m".into(),
            reviewer_model: None,
            run_dir: "/tmp/r".into(),
        })
        .unwrap();
    let run = RunRecord {
        id,
        host: "github.com".into(),
        head_sha: HEAD.into(),
    };
    // Make the bookkeeping insert fail after GitHub accepted the review.
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER boom BEFORE INSERT ON posted_reviews
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
        )
        .unwrap();
    let server = MockServer::start().await;
    mock_head(&server, HEAD).await;
    mock_bot(&server).await;
    mock_reviews(&server, vec![]).await;
    mock_post(&server, 1).await;
    let out = go(&server, &store, &run, false, false).await.unwrap();
    assert!(matches!(out, PostOutcome::Posted { .. }));
    assert_eq!(store.run_status(id).unwrap(), "posted");
}
