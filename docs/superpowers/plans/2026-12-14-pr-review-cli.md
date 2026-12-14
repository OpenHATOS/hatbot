# hatbot PR Review CLI Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build `hatbot`, a Rust CLI that reviews one GitHub pull request with two independent Claude Code instances driven through herdr-core, and posts the result as a GitHub App across github.com, GHES, and GHEC EMU.

**Architecture:** A single binary crate with a library module tree. The `cli` module parses the command. `target`, `config`, and `store` hold pure logic and SQLite state. `github` holds the App auth and REST/GraphQL client. `repo` manages the bare cache and worktrees. `stage` wraps `hc run` for each Claude instance. `review` validates `review.json` and builds the payload. `orchestrate` wires one run end to end.

**Tech Stack:** Rust edition 2024; `clap` (derive), `serde`/`serde_json`/`toml`, `tokio`, `reqwest` (rustls), `jsonwebtoken`, `rusqlite` (bundled), `sha2`, `thiserror`, `directories`; dev: `wiremock`, `tempfile`.

**Spec:** `docs/superpowers/specs/2026-12-14-pr-review-cli-design.md` (approved 2026-12-14). Executors read both.

## Global Constraints

- Binary name `hatbot`; crate at the repo root; edition `2024`.
- Config file: `~/.config/hatbot/config.toml`; override with env `HATBOT_CONFIG`.
- Database: `~/.local/share/hatbot/hatbot.db`; override with env `HATBOT_DB`.
- Cache and runs: `~/.cache/hatbot/repos/<host>/<owner>/<repo>.git` and `~/.cache/hatbot/runs/<run id>/`.
- Exactly one PR per invocation; `--trust <untrusted|trusted>` is required.
- `untrusted` stage tools: `Read`, `Grep`, `Glob`. `trusted` adds `Bash`. Both stages also get `Write` restricted to their own output file only (`report.md` for stage 1 is written by stage 1; stage 2 may write `report.md` and `review.json`).
- Installation tokens and private keys never appear in logs, errors, the database, worktree git config, or any Claude instance's environment.
- Large-PR limit: diff over 3,000 lines fails the run.
- `APPROVE` is allowed unless the host sets `allow_approve = false` (default `true`).
- Stage 2 never gets network tools and never calls GitHub; only the Rust process posts.
- Tests never call real GitHub or real Claude. Use `wiremock` and a fake `hc` script.

## Review Focus

1. **Diff containing CRLF line endings, non-UTF-8 bytes, or a binary file.** Expected: parsing does not panic; binary files appear by name only; CRLF diffs map line numbers correctly. (Task 9)
2. **PR with zero changed files, or an empty PR body.** Expected: run completes, and the summary says there were no changes to review; no inline comments. (Task 9)
3. **GHES base URL written with or without a trailing slash, or with `/api/v3` already present.** Expected: both forms normalise to the same endpoint, with no double slash or doubled path. (Task 3)
4. **Head SHA changes between stage start and posting (new push).** Expected: run is marked `stale`, nothing is posted, and the message names the old and new SHA. (Task 11)
5. **Inline comment on a line that has an existing resolved or outdated thread.** Expected: the comment is moved to `dropped` with reason `resolved` or `already discussed`, never posted. (Task 10)

Each line above has its test in the owning task below.

---

## File Structure

- `Cargo.toml` — package manifest.
- `src/main.rs` — entry point; calls `cli::run`.
- `src/lib.rs` — module declarations.
- `src/cli.rs` — clap definitions.
- `src/target.rs` — `Target` parsing.
- `src/config.rs` — TOML config and host profiles.
- `src/store.rs` — SQLite schema and queries.
- `src/github/mod.rs` — `GithubClient` facade.
- `src/github/auth.rs` — JWT and installation tokens.
- `src/github/api.rs` — REST calls: PR, diff, files, reviews, installation, post review, delete pending review.
- `src/github/graphql.rs` — review threads query.
- `src/repo.rs` — bare cache fetch and worktree create/remove.
- `src/run_dir.rs` — run directory layout, `context.json`, prompts.
- `src/stage.rs` — `hc run` wrapper and permission settings per trust level.
- `src/review.rs` — `review.json` types, validation, payload building.
- `src/orchestrate.rs` — one run end to end.
- `tests/` — integration tests; `tests/fixtures/` — diff, context, fake `hc`.

---

### Task 1: Crate scaffold and CLI surface

**Files:**
- Create: `Cargo.toml`, `src/main.rs`, `src/lib.rs`, `src/cli.rs`
- Test: `tests/cli_parse.rs`

**Interfaces:**
- Produces: `pub struct ReviewArgs { pub target: String, pub trust: Trust, pub dry_run: bool, pub force: bool }`, `pub enum Trust { Untrusted, Trusted }`, `pub fn cli::parse_from<I,T>(args: I) -> Commands`, `pub enum Commands { Review(ReviewArgs) }`.

- [ ] **Step 1: Write the failing test**

```rust
// tests/cli_parse.rs
use hatbot::cli::{parse_from, Commands, Trust};

#[test]
fn review_requires_trust() {
    assert!(hatbot::cli::try_parse_from(["hatbot", "review", "acme/app#7"]).is_err());
}

#[test]
fn review_parses_one_target_and_flags() {
    let c = parse_from(["hatbot", "review", "ghes:acme/app#7", "--trust", "trusted", "--dry-run"]);
    let Commands::Review(a) = c;
    assert_eq!(a.target, "ghes:acme/app#7");
    assert_eq!(a.trust, Trust::Trusted);
    assert!(a.dry_run);
    assert!(!a.force);
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --test cli_parse`
Expected: FAIL, `hatbot::cli` not found (crate does not exist yet).

- [ ] **Step 3: Implement the scaffold**

Create the package with `cargo init --name hatbot --edition 2024` in the repo root, then add dependencies with `cargo add clap --features derive`. In `src/cli.rs`, define `Trust` as a `clap::ValueEnum` (`untrusted`, `trusted`), `ReviewArgs` with `#[arg(long, value_enum)] trust: Trust` (required), and `Commands::Review` as a subcommand. Expose `try_parse_from` (returns `Result`) and `parse_from` (panics on error, for tests). Keep `src/lib.rs` declaring `pub mod cli;`. `src/main.rs` calls `hatbot::cli::parse_from` and prints the parsed args for now.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test --test cli_parse`
Expected: 2 passed.

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock src tests
git commit -m "feat: scaffold hatbot crate and review CLI surface"
```

---

### Task 2: Target parsing

**Files:**
- Create: `src/target.rs`
- Modify: `src/lib.rs` (add `pub mod target;`)
- Test: `src/target.rs` (unit tests in the module)

**Interfaces:**
- Produces: `pub struct Target { pub host: Option<String>, pub owner: String, pub repo: String, pub number: u64 }`, `impl FromStr for Target` with error type `TargetError`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn parses_bare_form() {
    let t: Target = "acme/app#7".parse().unwrap();
    assert_eq!((t.host.as_deref(), t.owner.as_str(), t.repo.as_str(), t.number), (None, "acme", "app", 7));
}
#[test]
fn parses_host_prefixed_form() {
    let t: Target = "ghes:acme/app#7".parse().unwrap();
    assert_eq!(t.host.as_deref(), Some("ghes"));
}
#[test]
fn rejects_missing_number_and_extra_slashes() {
    assert!("acme/app".parse::<Target>().is_err());
    assert!("acme/app/x#1".parse::<Target>().is_err());
    assert!("acme/app#0".parse::<Target>().is_err());
    assert!("acme/app#abc".parse::<Target>().is_err());
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test target::`
Expected: FAIL, `Target` not defined.

- [ ] **Step 3: Implement**

Split on the first `:` (if present) for the host, then on `#` for the number (must be `> 0`), then on `/` for exactly two non-empty segments. Return `TargetError` otherwise.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test target::`
Expected: 3 passed.

- [ ] **Step 5: Commit**

```bash
git add src/target.rs src/lib.rs
git commit -m "feat: parse PR target with optional host prefix"
```

---

### Task 3: Configuration and host profiles

**Files:**
- Create: `src/config.rs`
- Modify: `src/lib.rs`
- Test: `src/config.rs` (unit tests), `tests/fixtures/config.toml`

**Interfaces:**
- Produces: `pub struct Config { pub default_host: Option<String>, pub hosts: BTreeMap<String, HostProfile>, pub finder_model: Option<String>, pub reviewer_model: Option<String>, pub keep_worktrees: bool }`, `pub struct HostProfile { pub api_base_url: Url, pub web_base_url: Url, pub app_id: u64, pub private_key_path: PathBuf, pub ca_bundle: Option<PathBuf>, pub installation_id: Option<u64>, pub allow_approve: bool }`, `pub fn Config::load(path: &Path) -> Result<Config, ConfigError>`, `pub fn Config::resolve_host(&self, requested: Option<&str>) -> Result<(&str, &HostProfile), ConfigError>`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn ghes_base_url_is_normalised() {
    // inputs: "https://ghe.example.com/api/v3", "https://ghe.example.com/api/v3/", "https://ghe.example.com"
    // expected for all three: "https://ghe.example.com/api/v3/"
    // (fixture writes each as a separate host profile and loads it)
}
#[test]
fn bare_target_uses_default_host() { /* default_host = "github" -> resolve_host(None) returns "github" */ }
#[test]
fn unknown_host_is_an_error() { /* resolve_host(Some("nope")) -> ConfigError::UnknownHost("nope") */ }
#[test]
fn bare_target_without_default_is_an_error() { /* resolve_host(None) with no default -> ConfigError::NoHost */ }
#[test]
fn allow_approve_defaults_to_true_and_keep_worktrees_to_false() { /* minimal profile */ }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test config::`
Expected: FAIL, types not defined.

- [ ] **Step 3: Implement**

Use `serde` with `#[serde(default)]` for defaults. Normalise `api_base_url` by stripping trailing `/`, appending `/api/v3` only when the host is not `api.github.com` and the path does not already end in `/api/v3`, then ensuring a trailing `/` for `Url::join`. Honour `HATBOT_CONFIG` if set, otherwise use `directories` for the config dir. A missing file is `ConfigError::Missing(path)`, not a default config.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test config::`
Expected: all config tests pass.

- [ ] **Step 5: Commit**

```bash
git add src/config.rs src/lib.rs tests/fixtures/config.toml
git commit -m "feat: load per-host GitHub App config profiles"
```

---

### Task 4: SQLite store

**Files:**
- Create: `src/store.rs`
- Modify: `src/lib.rs`
- Test: `src/store.rs` (unit tests with in-memory DB)

**Interfaces:**
- Produces: `pub struct Store`, `Store::open(path: &Path) -> Result<Store>`, `Store::open_in_memory() -> Result<Store>`, `insert_run(&NewRun) -> Result<i64>`, `set_run_status(id: i64, status: RunStatus, error: Option<&str>) -> Result<()>`, `insert_stage(run_id, StageKind, terminal: Option<&str>) -> Result<i64>`, `finish_stage(id, status: StageStatus, report: Option<&Path>, review: Option<&Path>) -> Result<()>`, `record_posted_review(run_id, review_id: u64, url: &str, event: &str, comment_count: u32) -> Result<()>`, `record_posted_comment(run_id, &CommentKey, body_sha256: &str) -> Result<()>`, `posted_comment_exists(&CommentKey, body_sha256: &str) -> Result<bool>`, `touch_host(name, api_base_url, app_id) -> Result<bool /* config changed */>`, `find_reviewed_head(host, owner, repo, pr, head_sha) -> Result<Option<i64>>`.
- `RunStatus`: `Running, Reviewed, Posted, Failed, Stale, SkippedDuplicate`. `StageKind`: `Finder, Reviewer`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn migrations_create_all_tables() { /* open_in_memory, query sqlite_master for runs, stages, posted_reviews, posted_comments, hosts_seen */ }
#[test]
fn run_lifecycle_round_trips() { /* insert_run -> set_run_status(Posted) -> row has status "posted" */ }
#[test]
fn posted_comment_is_found_by_key_and_hash() { /* record then posted_comment_exists true; different hash false */ }
#[test]
fn touch_host_reports_changed_api_url() { /* first touch false; same url false; new url true */ }
#[test]
fn find_reviewed_head_matches_only_that_sha() { /* insert run with sha A, lookup A -> Some, lookup B -> None */ }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test store::`
Expected: FAIL, `Store` not defined.

- [ ] **Step 3: Implement**

Add `rusqlite` with the `bundled` feature. Create the schema in one `execute_batch` on open, guarded by `PRAGMA user_version`. Use the column sets from the spec: `runs`, `stages`, `posted_reviews`, `posted_comments` (unique on host, owner, repo, pr, path, line, body hash), and `hosts_seen`. Store timestamps as RFC 3339 text. Do not store tokens, keys, diffs, or report text.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test store::`
Expected: 5 passed.

- [ ] **Step 5: Commit**

```bash
git add src/store.rs src/lib.rs Cargo.toml Cargo.lock
git commit -m "feat: add SQLite run store with schema versioning"
```

---

### Task 5: GitHub App authentication

**Files:**
- Create: `src/github/mod.rs`, `src/github/auth.rs`
- Modify: `src/lib.rs`
- Test: `src/github/auth.rs` (unit), with `wiremock` for the token exchange

**Interfaces:**
- Produces: `pub fn auth::app_jwt(app_id: u64, key_pem: &[u8], now: i64) -> Result<String, AuthError>`, `pub async fn auth::installation_token(http: &reqwest::Client, api_base: &Url, jwt: &str, installation_id: u64) -> Result<InstallationToken, AuthError>`, `pub struct InstallationToken(String)` with a `Debug` impl that prints `[redacted]`, and `pub async fn auth::installation_for_repo(http, api_base, jwt, owner, repo) -> Result<u64, AuthError>`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn jwt_claims_have_app_issuer_and_short_lifetime() {
    // generate an RSA test key (fixture tests/fixtures/app-test.pem); decode with jsonwebtoken
    // iss == "123", iat == now-60, exp == now+540 (9 minutes), alg RS256
}
#[test]
fn installation_token_debug_is_redacted() { /* format!("{:?}") does not contain the token string */ }
#[tokio::test]
async fn token_exchange_posts_to_installation_endpoint() {
    // wiremock: POST /app/installations/55/access_tokens with Bearer jwt -> 201 {"token":"ghs_x"}
}
#[tokio::test]
async fn installation_lookup_uses_repo_path() { /* GET /repos/acme/app/installation -> {"id":55} */ }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test github::auth`
Expected: FAIL, functions not defined.

- [ ] **Step 3: Implement**

Add `jsonwebtoken`, `reqwest` (features `json`, `rustls-tls`), `tokio`, `wiremock` (dev). Use `EncodingKey::from_rsa_pem` and `Algorithm::RS256`. Build the request URL with `Url::join` against a base that ends in `/`. Send headers `Accept: application/vnd.github+json` and `X-GitHub-Api-Version: 2022-11-28`. Add the CA bundle from the host profile when present (`reqwest::Certificate::from_pem`).

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test github::auth`
Expected: 4 passed.

- [ ] **Step 5: Commit**

```bash
git add src/github src/lib.rs tests/fixtures/app-test.pem Cargo.toml Cargo.lock
git commit -m "feat: GitHub App JWT and installation token exchange"
```

---

### Task 6: GitHub REST and GraphQL client

**Files:**
- Create: `src/github/api.rs`, `src/github/graphql.rs`
- Modify: `src/github/mod.rs`
- Test: `tests/github_api.rs` (wiremock)

**Interfaces:**
- Produces on `GithubClient { http, api_base, token }`:
  - `async fn pull(&self, t: &Target) -> Result<PullInfo>` (title, body, head sha, base sha, user login and type, `changed_files`, `additions+deletions`, `head_repo_fork: bool`)
  - `async fn diff(&self, t: &Target) -> Result<String>` (`Accept: application/vnd.github.diff`)
  - `async fn files(&self, t: &Target) -> Result<Vec<ChangedFile>>` (paginated; `ChangedFile { path, status, patch: Option<String> }`)
  - `async fn file_at(&self, t: &Target, path: &str, sha: &str) -> Result<Option<String>>` (Contents API; `None` for 404)
  - `async fn reviews(&self, t: &Target) -> Result<Vec<ReviewInfo>>` (`ReviewInfo { id, user_id, user_type, state, commit_id, body, html_url }`)
  - `async fn review_threads(&self, t: &Target) -> Result<Vec<ThreadInfo>>` (GraphQL `reviewThreads`; `ThreadInfo { path, line: Option<u32>, is_resolved: bool, is_outdated: bool, comments: Vec<String> }`)
  - `async fn bot_user_id(&self, app_slug: &str) -> Result<u64>`
  - `async fn post_review(&self, t: &Target, payload: &ReviewPayload) -> Result<ReviewInfo>`
  - `async fn delete_pending_review(&self, t: &Target, review_id: u64) -> Result<()>`
  - `async fn current_head_sha(&self, t: &Target) -> Result<String>`
- Errors: `GithubError::Status { code, message }` with `message` from GitHub's JSON, never the token.

- [ ] **Step 1: Write the failing tests**

```rust
// tests/github_api.rs, using wiremock
#[tokio::test] async fn pull_maps_head_sha_and_fork_flag() { /* GET /repos/acme/app/pulls/7 */ }
#[tokio::test] async fn files_follow_pagination() { /* Link header with rel="next" -> two pages merged */ }
#[tokio::test] async fn file_at_returns_none_on_404() { }
#[tokio::test] async fn review_threads_map_resolved_and_outdated() { /* GraphQL POST /graphql, fixture response with one resolved, one outdated */ }
#[tokio::test] async fn post_review_sends_commit_id_and_comments() { /* body matches payload JSON; returns id */ }
#[tokio::test] async fn error_message_is_surfaced_without_token() { /* 422 with message -> GithubError::Status carries message; debug output lacks "ghs_" */ }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --test github_api`
Expected: FAIL, client not defined.

- [ ] **Step 3: Implement**

Send `Authorization: Bearer <token>`. Follow `Link: rel="next"` for `files` and `reviews`. For the GraphQL call, POST `{api_base}graphql`, deriving the GraphQL host from `api_base` (on GHES the path is `/api/graphql`; on github.com it is `api.github.com/graphql`); use the `reviewThreads(first: 100)` query with `isResolved`, `isOutdated`, `path`, `line`, and comment bodies. Page thread results if `hasNextPage` is set. Build REST URLs from `api_base` with `Url::join`.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test --test github_api`
Expected: 6 passed.

- [ ] **Step 5: Commit**

```bash
git add src/github tests/github_api.rs
git commit -m "feat: GitHub REST and GraphQL client for PR review"
```

---

### Task 7: Repo cache and worktrees

**Files:**
- Create: `src/repo.rs`
- Modify: `src/lib.rs`
- Test: `tests/repo_worktree.rs` (local bare repos, no network)

**Interfaces:**
- Produces: `pub struct RepoCache { root: PathBuf }`, `pub fn bare_path(&self, host: &str, owner: &str, repo: &str) -> PathBuf`, `pub fn fetch_pr(&self, host: &str, owner: &str, repo: &str, number: u64, remote_url: &str, basic_auth: Option<(&str, &str)>) -> Result<()>`, `pub fn add_worktree(bare: &Path, sha: &str, dest: &Path) -> Result<()>`, `pub fn remove_worktree(bare: &Path, dest: &Path) -> Result<()>`.
- `fetch_pr` runs `git fetch <remote> +refs/pull/<N>/head:refs/hatbot/pr/<N>`. Credentials are passed only as `-c http.extraHeader=Authorization: Basic …` on that one process.

- [ ] **Step 1: Write the failing tests**

```rust
// Create a local "remote" with a commit and a refs/pull/7/head ref, then:
#[test] fn fetch_pr_creates_bare_cache_and_pr_ref() { }
#[test] fn add_worktree_is_detached_at_sha() { /* git -C dest rev-parse HEAD == sha; `git branch` shows no new branch */ }
#[test] fn token_is_not_written_to_git_config() { /* after fetch, `git config --list` in bare repo lacks the token string */ }
#[test] fn remove_worktree_deletes_directory() { }
#[test] fn crlf_and_binary_file_survive_checkout() { /* file with \r\n and a binary blob checked out byte-identical */ }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --test repo_worktree`
Expected: FAIL, module not defined.

- [ ] **Step 3: Implement**

Shell out to `git` with `std::process::Command`, always passing `-C <path>`. Never run `git config` to store credentials. Set `GIT_TERMINAL_PROMPT=0` so a missing credential fails fast. Map non-zero exits to `RepoError::Git { args, stderr }`, with the basic-auth header redacted from `args`.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test --test repo_worktree`
Expected: 5 passed.

- [ ] **Step 5: Commit**

```bash
git add src/repo.rs src/lib.rs tests/repo_worktree.rs
git commit -m "feat: bare repo cache and detached worktrees for PR reviews"
```

---

### Task 8: Run directory and context file

**Files:**
- Create: `src/run_dir.rs`
- Modify: `src/lib.rs`
- Test: `src/run_dir.rs` (unit tests with `tempfile`)

**Interfaces:**
- Produces: `pub struct RunDir { pub root: PathBuf }`, `RunDir::create(base: &Path, run_id: &str) -> Result<RunDir>`, `RunDir::worktree(&self) -> PathBuf`, `RunDir::report(&self) -> PathBuf`, `RunDir::review(&self) -> PathBuf`, `RunDir::write_context(&self, ctx: &Context) -> Result<()>`, `RunDir::write_diff(&self, diff: &str) -> Result<()>`, `RunDir::write_prompts(&self, trust: Trust) -> Result<()>`.
- `Context { pr: PullInfo, files: Vec<ChangedFile>, reviews: Vec<ReviewInfo>, threads: Vec<ThreadInfo>, bot_user_id: u64 }`. Files over 200 KB have `patch` removed and a `truncated: true` flag set.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn context_json_contains_threads_and_resolved_flag() { }
#[test] fn oversized_file_is_listed_without_patch() { }
#[test] fn prompts_mention_only_their_own_output_path() { /* finder prompt names report.md; reviewer prompt names review.json and report.md */ }
#[test] fn run_dir_layout_matches_spec() { /* worktree/, report.md path, review.json path under root */ }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test run_dir::`
Expected: FAIL.

- [ ] **Step 3: Implement**

Write prompts as static templates with `{pr}`, `{report}`, and `{review}` placeholders filled in. The stage 2 prompt must say it may not re-raise anything in `context.json.threads`, resolved or open. Stage 1 must say it must not post or call any tool that talks to GitHub.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test run_dir::`
Expected: 4 passed.

- [ ] **Step 5: Commit**

```bash
git add src/run_dir.rs src/lib.rs
git commit -m "feat: per-run directory, context file, and stage prompts"
```

---

### Task 9: Stage runner over herdr-core

**Files:**
- Create: `src/stage.rs`, `tests/fixtures/fake-hc.sh`
- Modify: `src/lib.rs`
- Test: `tests/stage_runner.rs`

**Interfaces:**
- Produces: `pub struct StageSpec { pub kind: StageKind, pub cwd: PathBuf, pub prompt_file: PathBuf, pub output: PathBuf, pub model: Option<String>, pub trust: Trust, pub allowed_writes: Vec<PathBuf> }`, `pub fn run_stage(hc: &Path, spec: &StageSpec) -> Result<StageResult, StageError>` returning `StageResult { terminal: String, output_exists: bool }`, and `pub fn allowed_tools(kind: StageKind, trust: Trust) -> Vec<&'static str>`.
- `hc run` is invoked with the `claude` command, prompt text read from the prompt file, `cwd` set on the process, and `--allowed-tools` and `--add-dir` derived from the spec. Check the exact Claude Code flag names against `claude --help` before implementing; record them in `stage.rs` as constants.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn untrusted_tools_are_read_only() { /* allowed_tools(Finder, Untrusted) == ["Read","Grep","Glob"] */ }
#[test] fn trusted_adds_bash() { /* contains "Bash" */ }
#[test] fn reviewer_can_write_report_and_review_only() { /* allowed_writes list contains exactly report.md and review.json */ }
#[test] fn run_stage_passes_cwd_and_reports_missing_output() {
    // fake-hc.sh records argv and cwd to a file, writes nothing; expect output_exists == false
}
#[test] fn run_stage_fails_when_hc_missing() { /* hc path does not exist -> StageError::HcNotFound */ }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --test stage_runner`
Expected: FAIL.

- [ ] **Step 3: Implement**

Use `std::process::Command` with `current_dir(spec.cwd)`. Pass the prompt via a file argument, not inline text, so PR content cannot break shell quoting. Write a per-stage settings file into the run directory with the tool allowlist and write rules; pass it to Claude Code. Wait for the `hc` process to exit. Never pass the installation token in the environment. Clear the environment of `GH_TOKEN`, `GITHUB_TOKEN`, and any `HATBOT_*` key variables before spawning.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test --test stage_runner`
Expected: 5 passed.

- [ ] **Step 5: Commit**

```bash
git add src/stage.rs src/lib.rs tests/stage_runner.rs tests/fixtures/fake-hc.sh
git commit -m "feat: run finder and reviewer stages through herdr-core"
```

---

### Task 10: Review output validation

**Files:**
- Create: `src/review.rs`
- Modify: `src/lib.rs`
- Test: `src/review.rs` (unit tests)

**Interfaces:**
- Produces: `pub struct ReviewOutput { pub event: Event, pub summary: String, pub comments: Vec<InlineComment>, pub dropped: Vec<Dropped> }`, `pub enum Event { Comment, RequestChanges, Approve }`, `pub struct InlineComment { pub path: String, pub line: u32, pub side: Side, pub body: String }`, `pub fn validate(out: &ReviewOutput, ctx: &ValidationContext) -> Result<Validated, ReviewError>` where `ValidationContext { diff_lines: DiffIndex, threads: &[ThreadInfo], allow_approve: bool, posted_hashes: &dyn Fn(&InlineComment) -> bool }` and `Validated { payload_comments: Vec<InlineComment>, extra_notes: Vec<String>, dropped: Vec<Dropped> }`.
- `DiffIndex::from_patch(diff: &str) -> DiffIndex` maps `(path, side, line)` to presence.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn missing_summary_fails() { }
#[test] fn approve_rejected_when_host_disallows() { }
#[test] fn request_changes_needs_a_comment_or_blocking_summary() { /* no comments and empty summary -> error */ }
#[test] fn comment_outside_diff_moves_to_extra_notes() { }
#[test] fn comment_on_resolved_thread_is_dropped() { /* reason "resolved" */ }
#[test] fn comment_on_open_thread_is_dropped() { /* reason "already discussed" */ }
#[test] fn comment_matching_posted_hash_is_dropped() { }
#[test] fn crlf_patch_maps_lines_correctly() { /* DiffIndex::from_patch on CRLF text finds line 42 */ }
#[test] fn binary_patch_does_not_panic() { /* "Binary files differ" entry -> path present, no lines */ }
#[test] fn empty_diff_yields_no_inline_comments_without_error() { }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test review::`
Expected: FAIL.

- [ ] **Step 3: Implement**

Parse hunk headers `@@ -a,b +c,d @@` to build the RIGHT-side index from `+` and context lines, and the LEFT-side index from `-` and context lines. Strip `\r` before matching. Matching a thread: same path and same line (or `line` absent in the thread, in which case match by path).

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test review::`
Expected: 10 passed.

- [ ] **Step 5: Commit**

```bash
git add src/review.rs src/lib.rs
git commit -m "feat: validate reviewer output against diff and existing threads"
```

---

### Task 11: Payload build, staleness, duplicate check, and posting

**Files:**
- Modify: `src/review.rs` (payload builder), `src/github/api.rs` (already has `post_review`)
- Create: `src/post.rs`
- Modify: `src/lib.rs`
- Test: `tests/post_flow.rs` (wiremock)

**Interfaces:**
- Produces: `pub struct ReviewPayload { pub commit_id: String, pub event: Event, pub body: String, pub comments: Vec<InlineComment> }` (serialises to GitHub's shape), `pub async fn post::publish(client: &GithubClient, store: &Store, t: &Target, run: &RunRecord, validated: Validated, dry_run: bool, force: bool) -> Result<PostOutcome, PostError>`, `PostOutcome::{ DryRun(ReviewPayload), Posted { url: String }, Stale { old: String, new: String }, SkippedDuplicate { url: String } }`.

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test] async fn stale_head_posts_nothing() { /* current_head_sha returns new sha -> Stale; mock POST not called (expect(0)) */ }
#[tokio::test] async fn existing_app_review_for_head_skips_unless_forced() { /* reviews contains bot review with commit_id == head -> SkippedDuplicate */ }
#[tokio::test] async fn force_posts_even_when_already_reviewed() { }
#[tokio::test] async fn pending_review_from_failed_run_is_deleted_before_post() { /* DELETE called once */ }
#[tokio::test] async fn posted_comment_hashes_are_recorded() { /* store has one posted_comments row after success */ }
#[test] fn payload_serialises_event_and_comment_shape() { /* JSON has event, commit_id, body, comments[].path/line/side/body */ }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --test post_flow`
Expected: FAIL.

- [ ] **Step 3: Implement**

Order of checks: current head SHA, then duplicate check (the `runs` table first, then GitHub reviews where `user.id == bot_user_id` and `commit_id == head`), then pending cleanup, then post. Append `extra_notes` and `dropped` reasons (not the dropped text) to the summary body under "Other notes". Record the review and each posted comment hash in the store only after a 2xx.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test --test post_flow`
Expected: 6 passed.

- [ ] **Step 5: Commit**

```bash
git add src/post.rs src/review.rs src/lib.rs tests/post_flow.rs
git commit -m "feat: post validated reviews as the GitHub App with staleness and duplicate checks"
```

---

### Task 12: Orchestrator and `hatbot review` command

**Files:**
- Create: `src/orchestrate.rs`
- Modify: `src/main.rs`, `src/lib.rs`, `src/cli.rs` (dispatch)
- Test: `tests/end_to_end.rs` (fake `hc`, wiremock, local bare repo)

**Interfaces:**
- Produces: `pub async fn orchestrate::run_review(args: &ReviewArgs, cfg: &Config, store: &Store, hc: &Path) -> Result<PostOutcome, RunError>`.
- Flow, exactly as the design's Flow section: resolve host, mint JWT and token, fetch PR and conversation state, enforce the 3,000-line limit, create run dir and worktree, run finder then reviewer, validate, publish. Always clean up the worktree on success unless `keep_worktrees`; keep it on failure and print its path. Record every stage and status in the store.

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test] async fn dry_run_end_to_end_prints_payload_and_posts_nothing() {
    // wiremock serves PR, diff, files, threads; fake-hc writes report.md then review.json; expect POST /reviews never called
}
#[tokio::test] async fn oversized_diff_fails_before_any_stage_runs() { /* fake-hc log file must not exist */ }
#[tokio::test] async fn missing_review_json_fails_and_keeps_worktree() { }
#[tokio::test] async fn successful_post_removes_worktree_by_default() { }
#[tokio::test] async fn trust_flag_reaches_stage_settings() { /* settings file for finder lists no Bash when untrusted */ }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --test end_to_end`
Expected: FAIL.

- [ ] **Step 3: Implement**

Build the run ID as `<UTC timestamp>-<short random>`. Store status transitions: `running`, then `reviewed` after stage 2 validates, then `posted`, `stale`, `skipped_duplicate`, or `failed`. Print the review URL on success. Map each `RunError` to a clear one-line message naming the item that failed, with no token and no key path content. Wire `main.rs` to load config (`HATBOT_CONFIG` aware), open the store (`HATBOT_DB` aware), locate `hc` with `which`-style lookup, and call `run_review`.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test --test end_to_end`
Expected: 5 passed.

- [ ] **Step 5: Commit**

```bash
git add src/orchestrate.rs src/main.rs src/lib.rs src/cli.rs tests/end_to_end.rs
git commit -m "feat: orchestrate a single PR review through both stages"
```

---

### Task 13: Documentation and manual verification

**Files:**
- Create: `README.md` (replace the existing 52-byte file), `docs/config.example.toml`
- Test: manual checklist below

- [ ] **Step 1: Write the example config**

Create `docs/config.example.toml` with one `[hosts.github]` profile (`api_base_url = "https://api.github.com"`), one `[hosts.ghes]` profile (`api_base_url = "https://ghe.example.com/api/v3"`), and one `[hosts.emu]` profile. Use placeholder values only.

- [ ] **Step 2: Write the README**

Cover: what it does; creating a GitHub App per host with the three permissions; config and env vars; `hatbot review <host>:owner/repo#N --trust untrusted`; what `--trust trusted` allows; where the database and runs live.

- [ ] **Step 3: Manual verification**

Run: `cargo test` — expected: all tests pass.
Run: `cargo clippy --all-targets -- -D warnings` — expected: no warnings.
Run against one real PR with `--dry-run --trust untrusted` on a test repo that the App is installed on. Expected: a printed payload, the database has one `runs` row with status `reviewed`, and nothing is posted to GitHub.

- [ ] **Step 4: Commit**

```bash
git add README.md docs/config.example.toml
git commit -m "docs: README and example host config"
```

---

## Self-Review

- **Spec coverage:** config profiles (Task 3), per-host App auth (Task 5), SQLite tables (Task 4), worktrees and token-free fetch (Task 7), two stages and their tools (Tasks 8, 9), validation and thread checks (Task 10), staleness, duplicate check, approve gate, posting (Task 11), one-PR CLI and `--trust` (Tasks 1, 12), 3,000-line limit (Task 12). The `allow_approve` gate is in Tasks 3 and 10.
- **Review Focus:** each of the five lines has its test in Tasks 3, 9, 10, 11, and 12 respectively.
- **Type consistency:** `Trust`, `Target`, `ThreadInfo`, `ReviewInfo`, `Validated`, `PostOutcome`, and `StageKind` are defined once and used with the same names in later tasks.
- **Open spec items carried as builder work:** exact Claude Code flag names (Task 9 says to check `claude --help`) and the exact `hc` completion check (Task 9 says to verify against `hc --help`).

