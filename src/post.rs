//! Final gate before GitHub: staleness, duplicate check, cleanup, post.

use sha2::{Digest, Sha256};

use crate::github::{GithubClient, GithubError, ReviewPayload};
use crate::review::{Event, Validated, build_payload};
use crate::store::{CommentKey, RunStatus, Store, StoreError};
use crate::target::Target;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecord {
    pub id: i64,
    pub host: String,
    pub head_sha: String,
}

#[derive(Debug)]
pub enum PostOutcome {
    DryRun(ReviewPayload),
    Posted { url: String },
    Stale { old: String, new: String },
    SkippedDuplicate { url: String },
}

#[derive(Debug, thiserror::Error)]
pub enum PostError {
    #[error("host profile has no `app_slug`; set hosts.<name>.app_slug to post reviews")]
    MissingAppSlug,
    #[error(transparent)]
    Github(#[from] GithubError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Lowercase hex SHA-256 of a comment body.
pub fn body_sha256(body: &str) -> String {
    Sha256::digest(body.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Gate and post a review. Any error marks the run `failed` before returning.
#[allow(clippy::too_many_arguments)]
pub async fn publish(
    client: &GithubClient,
    store: &Store,
    t: &Target,
    run: &RunRecord,
    validated: Validated,
    event: Event,
    summary: &str,
    app_slug: Option<&str>,
    dry_run: bool,
    force: bool,
) -> Result<PostOutcome, PostError> {
    let result = publish_inner(
        client, store, t, run, validated, event, summary, app_slug, dry_run, force,
    )
    .await;
    if let Err(e) = &result {
        // The original error is the one worth reporting; a failed status write is only warned about.
        if let Err(w) = store.set_run_status(run.id, RunStatus::Failed, Some(&e.to_string())) {
            eprintln!("warning: could not mark run {} failed: {w}", run.id);
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn publish_inner(
    client: &GithubClient,
    store: &Store,
    t: &Target,
    run: &RunRecord,
    validated: Validated,
    event: Event,
    summary: &str,
    app_slug: Option<&str>,
    dry_run: bool,
    force: bool,
) -> Result<PostOutcome, PostError> {
    // 1. Staleness: never post against a head that has moved.
    let current = client.current_head_sha(t).await?;
    if current != run.head_sha {
        store.set_run_status(run.id, RunStatus::Stale, None)?;
        return Ok(PostOutcome::Stale {
            old: run.head_sha.clone(),
            new: current,
        });
    }

    let payload = build_payload(&validated, event, &run.head_sha, summary);
    if dry_run {
        return Ok(PostOutcome::DryRun(payload));
    }

    let slug = app_slug.ok_or(PostError::MissingAppSlug)?;
    let bot_id = client.bot_user_id(slug).await?;
    let reviews = client.reviews(t).await?;
    let is_bot = |r: &crate::github::ReviewInfo| r.user_type == "Bot" && r.user_id == bot_id;

    // 2. Duplicate check: the store, then GitHub.
    let host = run.host.as_str();
    let in_store = store
        .find_reviewed_head(host, &t.owner, &t.repo, t.number, &run.head_sha)?
        .is_some();
    let on_github = reviews
        .iter()
        .find(|r| is_bot(r) && r.state != "PENDING" && r.commit_id == run.head_sha);
    if !force && (in_store || on_github.is_some()) {
        store.set_run_status(run.id, RunStatus::SkippedDuplicate, None)?;
        let url = on_github.map(|r| r.html_url.clone()).unwrap_or_default();
        return Ok(PostOutcome::SkippedDuplicate { url });
    }

    // 3. Remove pending reviews our App left behind from a failed run.
    for r in reviews.iter().filter(|r| is_bot(r) && r.state == "PENDING") {
        client.delete_pending_review(t, r.id).await?;
    }

    // 4. Post, then record only after success.
    let posted = client.post_review(t, &payload).await?;
    // GitHub accepted the review. From here a bookkeeping failure must not turn into a
    // `failed` run, because the review exists: warn and go on.
    if let Err(e) = store.set_run_status(run.id, RunStatus::Posted, None) {
        eprintln!(
            "warning: review posted ({}) but marking the run posted failed: {e}",
            posted.html_url
        );
    }
    let comments: Vec<(CommentKey, String)> = validated
        .payload_comments
        .iter()
        .map(|c| {
            let key = CommentKey {
                host: run.host.clone(),
                owner: t.owner.clone(),
                repo: t.repo.clone(),
                pr: t.number,
                path: c.path.clone(),
                line: Some(c.line),
            };
            (key, body_sha256(&c.body))
        })
        .collect();
    if let Err(e) = store.record_posted(
        run.id,
        posted.id,
        &posted.html_url,
        event.as_wire(),
        &comments,
    ) {
        eprintln!(
            "warning: review posted ({}) but recording it failed: {e}",
            posted.html_url
        );
    }
    Ok(PostOutcome::Posted {
        url: posted.html_url,
    })
}
