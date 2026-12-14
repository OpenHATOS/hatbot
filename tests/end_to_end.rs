//! End-to-end runs of `run_review_in` against a wiremock GitHub, a local bare
//! repo as the fetch remote (via a `file://` `web_base_url`), and a fake `hc`
//! that execs the stage script with a stub `claude` on PATH.

use std::path::{Path, PathBuf};
use std::process::Command;

use hatbot::cli::{ReviewArgs, Trust};
use hatbot::config::Config;
use hatbot::orchestrate::{Dirs, RunError, run_review_in};
use hatbot::post::PostOutcome;
use hatbot::store::Store;
use serde_json::json;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/app-test.pem");
const FAKE_HC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-hc.sh");
const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,1 +1,2 @@\n fn main() {}\n+fn extra() {}\n";
const REVIEW_JSON: &str = r#"{"event":"COMMENT","summary":"Looks fine overall.","comments":[{"path":"src/a.rs","line":2,"side":"RIGHT","body":"Consider removing this."}],"dropped":[]}"#;

struct Env {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    server: MockServer,
    cfg: Config,
    dirs: Dirs,
    hc: PathBuf,
    sha: String,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn chmod_x(p: &Path) {
    assert!(
        Command::new("chmod")
            .arg("+x")
            .arg(p)
            .status()
            .unwrap()
            .success()
    );
}

/// `diff_lines`: size of the diff served by the mock. `review_json`: what the reviewer stage writes
/// (`None` makes the stub write nothing).
async fn setup(diff: String, review_json: Option<&str>, app_slug: bool) -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();

    // Remote: <root>/remotes/acme/app.git with refs/pull/7/head.
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q"]);
    std::fs::write(work.join("a.txt"), "hi\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-q", "-m", "init"]);
    let sha = git(&work, &["rev-parse", "HEAD"]);
    let remote = root.join("remotes/acme/app.git");
    std::fs::create_dir_all(&remote).unwrap();
    git(&remote, &["init", "--bare", "-q"]);
    git(
        &work,
        &[
            "push",
            "-q",
            remote.to_str().unwrap(),
            "HEAD:refs/pull/7/head",
        ],
    );

    // Fake hc and claude stub.
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let rj = root.join("review.src.json");
    if let Some(r) = review_json {
        std::fs::write(&rj, r).unwrap();
    }
    let claude = bin.join("claude");
    std::fs::write(
        &claude,
        format!(
            "#!/bin/sh\ncat >/dev/null\necho \"$@\" >> '{r}/claude.log'\nwhile [ $# -gt 0 ]; do [ \"$1\" = --settings ] && S=\"$2\"; shift; done\nD=$(dirname \"$S\")\ncase \"$(basename \"$S\")\" in\n  finder.settings.json) echo '# report' > \"$D/report.md\";;\n  reviewer.settings.json) [ -f '{rj}' ] && cp '{rj}' \"$D/review.json\";;\nesac\nexit 0\n",
            r = root.display(),
            rj = rj.display()
        ),
    )
    .unwrap();
    let hc = bin.join("hc");
    std::fs::write(
        &hc,
        format!(
            "#!/bin/sh\necho invoked >> '{r}/hc.log'\nexport FAKE_HC_LOG='{r}/rec' FAKE_HC_EXEC=1\nPATH='{b}':\"$PATH\"\nexec '{f}' \"$@\"\n",
            r = root.display(),
            b = bin.display(),
            f = FAKE_HC
        ),
    )
    .unwrap();
    chmod_x(&claude);
    chmod_x(&hc);

    let server = MockServer::start().await;
    let cfg_path = root.join("config.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "default_host = \"gh\"\n[hosts.gh]\napi_base_url = \"https://api.github.com\"\nweb_base_url = \"file://{}\"\napp_id = 1\nprivate_key_path = \"{KEY}\"\ninstallation_id = 55\n{}",
            root.join("remotes").display(),
            if app_slug { "app_slug = \"app\"\n" } else { "" }
        ),
    )
    .unwrap();
    let mut cfg = Config::load(&cfg_path).unwrap();
    cfg.hosts.get_mut("gh").unwrap().api_base_url =
        Url::parse(&format!("{}/", server.uri())).unwrap();

    let line_count = diff.lines().count();
    mock_github(&server, &sha, diff, line_count).await;
    let dirs = Dirs {
        runs_root: root.join("runs"),
        repos_root: root.join("repos"),
    };
    Env {
        _tmp: tmp,
        root,
        server,
        cfg,
        dirs,
        hc,
        sha,
    }
}

async fn mock_github(server: &MockServer, sha: &str, diff: String, _n: usize) {
    let pull = json!({
        "title": "T", "body": "b", "head": {"sha": sha, "repo": {"full_name": "acme/app"}},
        "base": {"sha": "b", "repo": {"full_name": "acme/app"}},
        "user": {"login": "o", "type": "User"},
        "changed_files": 1, "additions": 1, "deletions": 0
    });
    Mock::given(method("POST"))
        .and(path("/app/installations/55/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"token": "ghs_secret"})))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7"))
        .respond_with(move |req: &wiremock::Request| {
            let accept = req
                .headers
                .get("accept")
                .map(|v| v.to_str().unwrap().to_string())
                .unwrap_or_default();
            if accept.contains("diff") {
                ResponseTemplate::new(200).set_body_string(diff.clone())
            } else {
                ResponseTemplate::new(200).set_body_json(pull.clone())
            }
        })
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7/files"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!([{"filename": "src/a.rs", "status": "modified", "patch": "@@ -1 +1,2 @@"}]),
        ))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/pulls/7/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues/7/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": 1, "body": "ISSUE-COMMENT-TEXT", "html_url": "https://x/c/1",
             "user": {"login": "octo", "id": 5, "type": "User"}}
        ])))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/users/app[bot]"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 4242})))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"data": {"repository": {"pullRequest": {"reviewThreads": {
            "pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": []}}}}}),
        ))
        .mount(server)
        .await;
}

fn args(trust: Trust, dry_run: bool) -> ReviewArgs {
    ReviewArgs {
        target: "acme/app#7".into(),
        trust,
        dry_run,
        force: false,
    }
}

fn run_dir_of(env: &Env) -> PathBuf {
    let mut it = std::fs::read_dir(&env.dirs.runs_root)
        .unwrap()
        .map(|e| e.unwrap().path());
    let p = it.next().expect("a run directory");
    assert!(it.next().is_none());
    p
}

async fn posts_to_reviews(env: &Env) -> usize {
    env.server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| {
            r.method.as_str() == "POST" && r.url.path() == "/repos/acme/app/pulls/7/reviews"
        })
        .count()
}

fn status_of(store: &Store, id: i64) -> String {
    store.run_status(id).unwrap()
}

#[tokio::test]
async fn dry_run_end_to_end_prints_payload_and_posts_nothing() {
    let env = setup(DIFF.into(), Some(REVIEW_JSON), true).await;
    let store = Store::open_in_memory().unwrap();
    let out = run_review_in(
        &args(Trust::Untrusted, true),
        &env.cfg,
        &store,
        &env.hc,
        &env.dirs,
    )
    .await
    .unwrap();
    match out {
        PostOutcome::DryRun(p) => {
            assert_eq!(p.commit_id, env.sha);
            assert_eq!(p.event, "COMMENT");
            assert_eq!(p.comments.len(), 1);
        }
        other => panic!("expected DryRun, got {other:?}"),
    }
    assert_eq!(posts_to_reviews(&env).await, 0);
    // The run left `running` and reached `reviewed`; it was never `posted`.
    assert_eq!(status_of(&store, 1), "reviewed");
    // The hc fake ran both stages.
    let hc_log = std::fs::read_to_string(env.root.join("hc.log")).unwrap();
    assert_eq!(hc_log.lines().count(), 2);
}

#[tokio::test]
async fn oversized_diff_fails_before_any_stage_runs() {
    let mut big = String::from(
        "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,1 +1,3100 @@\n",
    );
    for _ in 0..3100 {
        big.push_str("+x\n");
    }
    let env = setup(big, Some(REVIEW_JSON), true).await;
    let store = Store::open_in_memory().unwrap();
    let err = run_review_in(
        &args(Trust::Untrusted, true),
        &env.cfg,
        &store,
        &env.hc,
        &env.dirs,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, RunError::TooLarge { .. }), "{err}");
    assert!(!env.root.join("hc.log").exists(), "hc must not be invoked");
    assert_eq!(status_of(&store, 1), "failed");
}

#[tokio::test]
async fn missing_review_json_fails_and_keeps_worktree() {
    let env = setup(DIFF.into(), None, true).await;
    let store = Store::open_in_memory().unwrap();
    let err = run_review_in(
        &args(Trust::Untrusted, true),
        &env.cfg,
        &store,
        &env.hc,
        &env.dirs,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, RunError::MissingOutput { .. }), "{err}");
    assert_eq!(status_of(&store, 1), "failed");
    let rd = run_dir_of(&env);
    assert!(
        rd.join("worktree/a.txt").exists(),
        "worktree must be kept on failure"
    );
}

#[tokio::test]
async fn successful_post_removes_worktree_by_default() {
    let env = setup(DIFF.into(), Some(REVIEW_JSON), true).await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/pulls/7/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 9, "user": {"id": 4242, "type": "Bot"}, "state": "COMMENTED",
            "commit_id": env.sha, "body": "", "html_url": "https://example.com/r/9"})))
        .mount(&env.server)
        .await;
    let store = Store::open_in_memory().unwrap();
    let out = run_review_in(
        &args(Trust::Untrusted, false),
        &env.cfg,
        &store,
        &env.hc,
        &env.dirs,
    )
    .await
    .unwrap();
    match out {
        PostOutcome::Posted { url } => assert_eq!(url, "https://example.com/r/9"),
        other => panic!("expected Posted, got {other:?}"),
    }
    assert_eq!(status_of(&store, 1), "posted");
    assert_eq!(posts_to_reviews(&env).await, 1);
    let rd = run_dir_of(&env);
    assert!(
        !rd.join("worktree").exists(),
        "worktree must be removed after success"
    );
}

#[tokio::test]
async fn kept_worktree_when_config_says_so() {
    let mut env = setup(DIFF.into(), Some(REVIEW_JSON), true).await;
    env.cfg.keep_worktrees = true;
    let store = Store::open_in_memory().unwrap();
    run_review_in(
        &args(Trust::Untrusted, true),
        &env.cfg,
        &store,
        &env.hc,
        &env.dirs,
    )
    .await
    .unwrap();
    assert!(run_dir_of(&env).join("worktree").exists());
}

#[tokio::test]
async fn trust_flag_reaches_stage_settings() {
    for (trust, expect_bash) in [(Trust::Untrusted, false), (Trust::Trusted, true)] {
        let env = setup(DIFF.into(), Some(REVIEW_JSON), true).await;
        let store = Store::open_in_memory().unwrap();
        run_review_in(&args(trust, true), &env.cfg, &store, &env.hc, &env.dirs)
            .await
            .unwrap();
        let settings =
            std::fs::read_to_string(run_dir_of(&env).join("finder.settings.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&settings).unwrap();
        let allow: Vec<&str> = v["permissions"]["allow"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap())
            .collect();
        assert_eq!(allow.contains(&"Bash"), expect_bash, "{trust:?}: {allow:?}");
    }
}

#[tokio::test]
async fn error_display_never_leaks_token_or_key_path() {
    let mut env = setup(DIFF.into(), Some(REVIEW_JSON), true).await;
    env.cfg.hosts.get_mut("gh").unwrap().private_key_path = "/nonexistent/secret-key.pem".into();
    let store = Store::open_in_memory().unwrap();
    let err = run_review_in(
        &args(Trust::Untrusted, true),
        &env.cfg,
        &store,
        &env.hc,
        &env.dirs,
    )
    .await
    .unwrap_err();
    let text = err.chain();
    assert!(!text.contains("secret-key"), "{text}");
    assert!(!text.contains("ghs_secret"), "{text}");
}

async fn mount_post(env: &Env) {
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/pulls/7/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 9, "user": {"id": 4242, "type": "Bot"}, "state": "COMMENTED",
            "commit_id": env.sha, "body": "", "html_url": "https://example.com/r/9"})))
        .mount(&env.server)
        .await;
}

#[tokio::test]
async fn dry_run_does_not_block_a_later_real_post_on_the_same_head() {
    let env = setup(DIFF.into(), Some(REVIEW_JSON), true).await;
    mount_post(&env).await;
    let store = Store::open_in_memory().unwrap();
    let a = run_review_in(
        &args(Trust::Untrusted, true),
        &env.cfg,
        &store,
        &env.hc,
        &env.dirs,
    )
    .await
    .unwrap();
    assert!(matches!(a, PostOutcome::DryRun(_)));
    let b = run_review_in(
        &args(Trust::Untrusted, false),
        &env.cfg,
        &store,
        &env.hc,
        &env.dirs,
    )
    .await
    .unwrap();
    assert!(matches!(b, PostOutcome::Posted { .. }), "{b:?}");
    assert_eq!(posts_to_reviews(&env).await, 1);
}

#[tokio::test]
async fn posted_run_makes_second_non_forced_run_skip() {
    let env = setup(DIFF.into(), Some(REVIEW_JSON), true).await;
    mount_post(&env).await;
    let store = Store::open_in_memory().unwrap();
    run_review_in(
        &args(Trust::Untrusted, false),
        &env.cfg,
        &store,
        &env.hc,
        &env.dirs,
    )
    .await
    .unwrap();
    let b = run_review_in(
        &args(Trust::Untrusted, false),
        &env.cfg,
        &store,
        &env.hc,
        &env.dirs,
    )
    .await
    .unwrap();
    assert!(matches!(b, PostOutcome::SkippedDuplicate { .. }), "{b:?}");
    assert_eq!(posts_to_reviews(&env).await, 1);
}

#[tokio::test]
async fn token_never_appears_in_error_chain_or_db_after_it_is_minted() {
    // The stage fails (no review.json) after the installation token was exchanged.
    let env = setup(DIFF.into(), None, true).await;
    let store = Store::open_in_memory().unwrap();
    let err = run_review_in(
        &args(Trust::Untrusted, true),
        &env.cfg,
        &store,
        &env.hc,
        &env.dirs,
    )
    .await
    .unwrap_err();
    let minted = env
        .server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|r| r.url.path() == "/app/installations/55/access_tokens");
    assert!(
        minted,
        "the token must have been minted for this test to mean anything"
    );
    let stored = store.run_error(1).unwrap().expect("error stored");
    assert!(!err.chain().contains("ghs_secret"), "{}", err.chain());
    assert!(!format!("{err:?}").contains("ghs_secret"));
    assert!(!stored.contains("ghs_secret"), "{stored}");
}

#[tokio::test]
async fn quoted_review_values_are_not_stored_in_the_error_column() {
    let bad = r#"{"event":"SECRET-QUOTED-VALUE","summary":"s"}"#;
    let env = setup(DIFF.into(), Some(bad), true).await;
    let store = Store::open_in_memory().unwrap();
    let err = run_review_in(
        &args(Trust::Untrusted, true),
        &env.cfg,
        &store,
        &env.hc,
        &env.dirs,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, RunError::Review(_)), "{err}");
    let stored = store.run_error(1).unwrap().expect("error stored");
    assert_eq!(status_of(&store, 1), "failed");
    assert!(!stored.contains("SECRET-QUOTED-VALUE"), "{stored}");
    assert!(
        !err.chain().contains("SECRET-QUOTED-VALUE"),
        "{}",
        err.chain()
    );
}

#[tokio::test]
async fn startup_sweep_marks_older_running_rows_interrupted() {
    let env = setup(DIFF.into(), Some(REVIEW_JSON), true).await;
    let store = Store::open_in_memory().unwrap();
    let old = store
        .insert_run(&hatbot::store::NewRun {
            host: "gh".into(),
            owner: "acme".into(),
            repo: "app".into(),
            pr: 3,
            head_sha: "old".into(),
            finder_model: "m".into(),
            reviewer_model: None,
            run_dir: "/tmp/old".into(),
        })
        .unwrap();
    run_review_in(
        &args(Trust::Untrusted, true),
        &env.cfg,
        &store,
        &env.hc,
        &env.dirs,
    )
    .await
    .unwrap();
    assert_eq!(status_of(&store, old), "failed");
    assert_eq!(
        store.run_error(old).unwrap().as_deref(),
        Some("interrupted")
    );
}

#[tokio::test]
async fn issue_comments_reach_context_json() {
    let env = setup(DIFF.into(), Some(REVIEW_JSON), true).await;
    let store = Store::open_in_memory().unwrap();
    run_review_in(
        &args(Trust::Untrusted, true),
        &env.cfg,
        &store,
        &env.hc,
        &env.dirs,
    )
    .await
    .unwrap();
    let v: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(run_dir_of(&env).join("context.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(v["issue_comments"][0]["body"], "ISSUE-COMMENT-TEXT");
}

#[tokio::test]
async fn dropped_items_go_to_dropped_json_and_not_the_database() {
    let review = r#"{"event":"COMMENT","summary":"fine","comments":[],"dropped":[{"finding":"SECRET-DROP-TEXT","reason":"low confidence"}]}"#;
    let env = setup(DIFF.into(), Some(review), true).await;
    let db = env.root.join("h.db");
    let store = Store::open(&db).unwrap();
    run_review_in(
        &args(Trust::Untrusted, true),
        &env.cfg,
        &store,
        &env.hc,
        &env.dirs,
    )
    .await
    .unwrap();
    let dropped = std::fs::read_to_string(run_dir_of(&env).join("dropped.json")).unwrap();
    assert!(dropped.contains("SECRET-DROP-TEXT"), "{dropped}");
    drop(store);
    let raw = std::fs::read(&db).unwrap();
    let needle = b"SECRET-DROP-TEXT";
    assert!(
        !raw.windows(needle.len()).any(|w| w == needle),
        "drop text leaked into the database"
    );
}
