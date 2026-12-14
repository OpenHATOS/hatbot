//! One PR review, start to finish: fetch, stage 1, stage 2, validate, publish.

use std::cell::RefCell;
use std::error::Error as _;
use std::path::{Path, PathBuf};

use crate::cli::ReviewArgs;
use crate::config::{Config, ConfigError, HostProfile};
use crate::github::auth::{self, AuthError};
use crate::github::{GithubClient, GithubError};
use crate::post::{PostError, PostOutcome, RunRecord, body_sha256, publish};
use crate::repo::{RepoCache, RepoError};
use crate::review::{DiffIndex, ReviewError, ReviewOutput, ValidationContext, validate};
use crate::run_dir::{Context, RunDir, RunDirError};
use crate::stage::{StageError, StageKind, StageSpec, default_allowed_writes, run_stage};
use crate::store::{CommentKey, NewRun, RunStatus, StageStatus, Store, StoreError};
use crate::target::{Target, TargetError};

/// Reviews over this many diff lines are refused; a partial review is never posted.
pub const MAX_DIFF_LINES: usize = 3000;

/// Errors, one variant per failing step. Display names the step and item only;
/// the cause stays in `source()` and never holds a token, key path, or review text.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("cannot parse the review target")]
    Target(#[source] TargetError),
    #[error("cannot resolve the host profile")]
    Config(#[source] ConfigError),
    #[error("cannot read the App private key for host `{host}`")]
    ReadKey {
        host: String,
        #[source]
        source: std::io::Error,
    },
    #[error("GitHub App authentication failed at step `{step}`")]
    Auth {
        step: &'static str,
        #[source]
        source: AuthError,
    },
    #[error("GitHub request failed at step `{step}`")]
    Github {
        step: &'static str,
        #[source]
        source: GithubError,
    },
    #[error("diff has {lines} lines, over the {limit} line limit; not reviewing part of a PR")]
    TooLarge { lines: usize, limit: usize },
    #[error(
        "GitHub listed {listed} changed files but the PR has {expected}; the file list is truncated"
    )]
    FileListTruncated { listed: usize, expected: u64 },
    #[error("run directory step `{step}` failed")]
    RunDir {
        step: &'static str,
        #[source]
        source: RunDirError,
    },
    #[error("repo cache step `{step}` failed")]
    Repo {
        step: &'static str,
        #[source]
        source: RepoError,
    },
    #[error("stage `{stage}` failed to run")]
    Stage {
        stage: &'static str,
        #[source]
        source: StageError,
    },
    #[error("stage `{stage}` produced no usable {file}")]
    MissingOutput {
        stage: &'static str,
        file: &'static str,
    },
    #[error("cannot read {file} written by stage `{stage}`")]
    ReadOutput {
        stage: &'static str,
        file: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("review.json failed validation")]
    Review(#[source] ReviewError),
    #[error("database step `{step}` failed")]
    Store {
        step: &'static str,
        #[source]
        source: StoreError,
    },
    #[error("posting the review failed")]
    Post(#[source] PostError),
    #[error("cannot determine the home directory")]
    NoHome,
}

impl RunError {
    /// One-line message: the step, then its direct cause (one level, never deeper).
    pub fn chain(&self) -> String {
        match self.source() {
            Some(s) => format!("{self}: {s}"),
            None => self.to_string(),
        }
    }
}

/// Where run directories and the repo cache live.
#[derive(Debug, Clone)]
pub struct Dirs {
    pub runs_root: PathBuf,
    pub repos_root: PathBuf,
}

impl Dirs {
    pub fn default_dirs() -> Result<Dirs, RunError> {
        Ok(Dirs {
            runs_root: RunDir::default_root().map_err(|_| RunError::NoHome)?,
            repos_root: RepoCache::default_root().map_err(|_| RunError::NoHome)?,
        })
    }
}

/// `<UTC YYYYmmddTHHMMSSZ>-<8 hex chars>`.
pub fn new_run_id() -> String {
    format!(
        "{}-{:08x}",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ"),
        rand::random::<u32>()
    )
}

pub async fn run_review(
    args: &ReviewArgs,
    cfg: &Config,
    store: &Store,
    hc: &Path,
) -> Result<PostOutcome, RunError> {
    run_review_in(args, cfg, store, hc, &Dirs::default_dirs()?).await
}

fn st<T>(step: &'static str, r: Result<T, StoreError>) -> Result<T, RunError> {
    r.map_err(|source| RunError::Store { step, source })
}

fn gh<T>(step: &'static str, r: Result<T, GithubError>) -> Result<T, RunError> {
    r.map_err(|source| RunError::Github { step, source })
}

pub async fn run_review_in(
    args: &ReviewArgs,
    cfg: &Config,
    store: &Store,
    hc: &Path,
    dirs: &Dirs,
) -> Result<PostOutcome, RunError> {
    // Rows left `running` by a killed process are interrupted runs.
    st("sweep interrupted runs", store.sweep_interrupted())?;

    // 1. Target and host.
    let target: Target = args.target.parse().map_err(RunError::Target)?;
    let (host, profile) = cfg
        .resolve_host(target.host.as_deref())
        .map_err(RunError::Config)?;

    // 2. JWT and installation token.
    let key = std::fs::read(&profile.private_key_path).map_err(|source| RunError::ReadKey {
        host: host.to_string(),
        source,
    })?;
    let auth_err = |step| move |source| RunError::Auth { step, source };
    let http =
        auth::build_client(profile.ca_bundle.as_deref()).map_err(auth_err("build client"))?;
    let jwt = auth::app_jwt(profile.app_id, &key, chrono::Utc::now().timestamp())
        .map_err(auth_err("sign JWT"))?;
    let installation_id = match profile.installation_id {
        Some(id) => id,
        None => auth::installation_for_repo(
            &http,
            &profile.api_base_url,
            &jwt,
            &target.owner,
            &target.repo,
        )
        .await
        .map_err(auth_err("look up installation"))?,
    };
    let token = auth::installation_token(
        &http,
        &profile.api_base_url,
        &jwt,
        installation_id,
        &target.repo,
    )
    .await
    .map_err(auth_err("exchange installation token"))?;
    let client = GithubClient::new(http, profile.api_base_url.clone(), token.expose());

    if st(
        "record host",
        store.touch_host(host, profile.api_base_url.as_str(), profile.app_id),
    )? {
        eprintln!("warning: the configuration for host `{host}` changed since its last run");
    }

    // 3. PR metadata. The run row needs the head SHA, so it starts here.
    let pull = gh("fetch PR", client.pull(&target).await)?;
    let run_id_str = new_run_id();
    let rd = RunDir::create(&dirs.runs_root, &run_id_str).map_err(|source| RunError::RunDir {
        step: "create",
        source,
    })?;
    let run_id = st(
        "insert run",
        store.insert_run(&NewRun {
            host: host.to_string(),
            owner: target.owner.clone(),
            repo: target.repo.clone(),
            pr: target.number,
            head_sha: pull.head_sha.clone(),
            finder_model: cfg.finder_model.clone().unwrap_or_else(|| "default".into()),
            reviewer_model: cfg.reviewer_model.clone(),
            run_dir: rd.root.clone(),
        }),
    )?;
    let run = RunRecord {
        id: run_id,
        host: host.to_string(),
        head_sha: pull.head_sha.clone(),
    };

    // Everything before `publish` marks the run failed on error (publish does its own).
    let mut worktree_exists = false;
    let prepared = prepare_and_review(
        args,
        cfg,
        store,
        hc,
        dirs,
        &client,
        token.expose(),
        &target,
        host,
        profile,
        &rd,
        &run,
        pull,
        &mut worktree_exists,
    )
    .await;
    let (validated, out) = match prepared {
        Ok(Step::Review(v, o)) => (v, o),
        Ok(Step::Skip(outcome)) => {
            return match st(
                "mark skipped",
                store.set_run_status(run.id, RunStatus::SkippedDuplicate, None),
            ) {
                Ok(()) => Ok(outcome),
                Err(e) => Err(fail(store, &run, &rd, worktree_exists, e)),
            };
        }
        Err(e) => return Err(fail(store, &run, &rd, worktree_exists, e)),
    };

    if let Err(e) = st(
        "mark reviewed",
        store.set_run_status(run.id, RunStatus::Reviewed, None),
    ) {
        return Err(fail(store, &run, &rd, worktree_exists, e));
    }
    let result = publish(
        &client,
        store,
        &target,
        &run,
        validated,
        out.event,
        &out.summary,
        Some(profile.app_slug.as_str()),
        args.dry_run,
        args.force,
    )
    .await;
    let cache = RepoCache::new(dirs.repos_root.clone());
    match result {
        Ok(outcome) => {
            if !cfg.keep_worktrees {
                let bare = cache.bare_path(host, &target.owner, &target.repo);
                if let Err(e) = RepoCache::remove_worktree(&bare, &rd.worktree()) {
                    eprintln!(
                        "warning: could not remove worktree {}: {e}",
                        rd.worktree().display()
                    );
                }
            }
            Ok(outcome)
        }
        Err(e) => {
            eprintln!("run directory kept at {}", rd.root.display());
            Err(RunError::Post(e))
        }
    }
}

/// Marks the run failed, tells the user where the run directory is, returns the error.
fn fail(
    store: &Store,
    run: &RunRecord,
    rd: &RunDir,
    worktree_exists: bool,
    e: RunError,
) -> RunError {
    // Only the step-level message is persisted; causes may carry text from outside
    // (GitHub, hc, the model) and stay out of the database.
    if let Err(w) = store.set_run_status(run.id, RunStatus::Failed, Some(&e.to_string())) {
        eprintln!("warning: could not mark run {} failed: {w}", run.id);
    }
    if worktree_exists {
        eprintln!("worktree kept at {}", rd.worktree().display());
    }
    eprintln!("run directory kept at {}", rd.root.display());
    e
}

enum Step {
    Skip(PostOutcome),
    Review(crate::review::Validated, ReviewOutput),
}

#[allow(clippy::too_many_arguments)]
async fn prepare_and_review(
    args: &ReviewArgs,
    cfg: &Config,
    store: &Store,
    hc: &Path,
    dirs: &Dirs,
    client: &GithubClient,
    token: &str,
    target: &Target,
    host: &str,
    profile: &HostProfile,
    rd: &RunDir,
    run: &RunRecord,
    pull: crate::github::PullInfo,
    worktree_exists: &mut bool,
) -> Result<Step, RunError> {
    let diff = gh("fetch diff", client.diff(target).await)?;
    let lines = diff.lines().count();
    if lines > MAX_DIFF_LINES {
        return Err(RunError::TooLarge {
            lines,
            limit: MAX_DIFF_LINES,
        });
    }
    let files = gh("fetch file list", client.files(target).await)?;
    if (files.len() as u64) < pull.changed_files {
        return Err(RunError::FileListTruncated {
            listed: files.len(),
            expected: pull.changed_files,
        });
    }
    let reviews = gh("fetch reviews", client.reviews(target).await)?;
    let issue_comments = gh("fetch issue comments", client.issue_comments(target).await)?;
    let threads = gh("fetch review threads", client.review_threads(target).await)?;
    let bot_user_id = gh(
        "look up bot user",
        client.bot_user_id(&profile.app_slug).await,
    )?;

    // Already reviewed this head: stop before spending any stage time.
    // (A dry run still wants the payload, so it never short-circuits.)
    if !args.dry_run && !args.force {
        let in_store = st(
            "check earlier runs",
            store.find_reviewed_head(
                host,
                &target.owner,
                &target.repo,
                target.number,
                &run.head_sha,
            ),
        )?
        .is_some();
        let on_github = reviews.iter().find(|r| {
            r.user_type == "Bot"
                && r.user_id == bot_user_id
                && r.state != "PENDING"
                && r.commit_id == run.head_sha
        });
        if in_store || on_github.is_some() {
            let url = on_github.map(|r| r.html_url.clone()).unwrap_or_default();
            return Ok(Step::Skip(PostOutcome::SkippedDuplicate { url }));
        }
    }

    // 4. Run directory contents, fetch, worktree.
    let ctx = Context {
        pr: pull,
        files,
        reviews,
        threads: threads.clone(),
        issue_comments,
        bot_user_id,
    };
    let rde = |step| move |source| RunError::RunDir { step, source };
    rd.write_context(&ctx).map_err(rde("write context"))?;
    rd.write_diff(&diff).map_err(rde("write diff"))?;
    rd.write_prompts(args.trust).map_err(rde("write prompts"))?;

    let cache = RepoCache::new(dirs.repos_root.clone());
    let remote = format!(
        "{}/{}/{}.git",
        profile.web_base_url.as_str().trim_end_matches('/'),
        target.owner,
        target.repo
    );
    cache
        .fetch_pr(
            host,
            &target.owner,
            &target.repo,
            target.number,
            &remote,
            Some(("x-access-token", token)),
        )
        .map_err(|source| RunError::Repo {
            step: "fetch PR ref",
            source,
        })?;
    let bare = cache.bare_path(host, &target.owner, &target.repo);
    RepoCache::add_worktree(&bare, &run.head_sha, &rd.worktree()).map_err(|source| {
        RunError::Repo {
            step: "create worktree",
            source,
        }
    })?;
    *worktree_exists = true;

    // 5 and 6. Both stages.
    for (kind, model, name, output, prompt) in [
        (
            StageKind::Finder,
            cfg.finder_model.clone(),
            "finder",
            rd.report(),
            "finder.prompt.md",
        ),
        (
            StageKind::Reviewer,
            cfg.reviewer_model.clone(),
            "reviewer",
            rd.review(),
            "reviewer.prompt.md",
        ),
    ] {
        let stage_id = st("insert stage", store.insert_stage(run.id, kind, None))?;
        let spec = StageSpec {
            kind,
            cwd: rd.worktree(),
            prompt_file: rd.root.join(prompt),
            output: output.clone(),
            model,
            trust: args.trust,
            allowed_writes: default_allowed_writes(kind, rd),
            deny_read: crate::stage::default_deny_read(
                cfg.hosts.values().map(|h| h.private_key_path.as_path()),
            ),
        };
        let file = if kind == StageKind::Finder {
            "report.md"
        } else {
            "review.json"
        };
        let usable = match run_stage(hc, &spec) {
            Ok(r) => {
                if !r.terminal.is_empty() {
                    let _ = store.set_stage_terminal(stage_id, &r.terminal);
                }
                r.output_exists
                    && std::fs::metadata(&output)
                        .map(|m| m.len() > 0)
                        .unwrap_or(false)
            }
            Err(source) => {
                st(
                    "finish stage",
                    store.finish_stage(stage_id, StageStatus::Failed, None, None),
                )?;
                return Err(RunError::Stage {
                    stage: name,
                    source,
                });
            }
        };
        if !usable {
            st(
                "finish stage",
                store.finish_stage(stage_id, StageStatus::Failed, None, None),
            )?;
            return Err(RunError::MissingOutput { stage: name, file });
        }
        let (report, review) = (rd.report(), rd.review());
        st(
            "finish stage",
            store.finish_stage(
                stage_id,
                StageStatus::Done,
                Some(report.as_path()),
                (kind == StageKind::Reviewer).then_some(review.as_path()),
            ),
        )?;
    }

    // 7. Validate.
    let text = std::fs::read_to_string(rd.review()).map_err(|source| RunError::ReadOutput {
        stage: "reviewer",
        file: "review.json",
        source,
    })?;
    let out = ReviewOutput::parse(&text).map_err(RunError::Review)?;
    let store_err: RefCell<Option<StoreError>> = RefCell::new(None);
    let posted = |c: &crate::review::InlineComment| {
        let key = CommentKey {
            host: host.to_string(),
            owner: target.owner.clone(),
            repo: target.repo.clone(),
            pr: target.number,
            path: c.path.clone(),
            line: Some(c.line),
        };
        match store.posted_comment_exists(&key, &body_sha256(&c.body)) {
            Ok(b) => b,
            Err(e) => {
                *store_err.borrow_mut() = Some(e);
                false
            }
        }
    };
    let vctx = ValidationContext {
        diff_lines: DiffIndex::from_patch(&diff),
        threads: &threads,
        allow_approve: profile.allow_approve,
        posted_hashes: &posted,
    };
    let validated = validate(&out, &vctx);
    // A store failure inside the closure outranks whatever validate made of it.
    if let Some(source) = store_err.into_inner() {
        return Err(RunError::Store {
            step: "check posted comments",
            source,
        });
    }
    let validated = validated.map_err(RunError::Review)?;
    // Audit trail: dropped items go to the run directory, never to the database.
    rd.write_dropped(&validated.dropped)
        .map_err(rde("write dropped"))?;
    Ok(Step::Review(validated, out))
}

/// Print the outcome for the CLI.
pub fn print_outcome(outcome: &PostOutcome) {
    match outcome {
        PostOutcome::Posted { url } => println!("{url}"),
        PostOutcome::Stale { old, new } => {
            println!("stale: PR head moved from {old} to {new}; nothing posted")
        }
        PostOutcome::SkippedDuplicate { url } if url.is_empty() => {
            println!("skipped: this head was already reviewed")
        }
        PostOutcome::SkippedDuplicate { url } => {
            println!("skipped: this head was already reviewed: {url}")
        }
        PostOutcome::DryRun(p) => {
            println!("dry run: nothing posted");
            println!("{}", serde_json::to_string_pretty(p).unwrap_or_default());
        }
    }
}
