# PR Review CLI (hatbot) — Design

Date: 2026-12-14
Status: Approved by Kerry, 2026-12-14

## Intent

Kerry wants automated pull request reviews that do not come from Kerry's
personal GitHub account. Reviews are posted by a GitHub App, so PR
automation can tell a bot review apart from a human review by author type
(`Bot`, login ending in `[bot]`) and take different actions for each.

The first version is a Rust CLI run by hand on Kerry's machine. Kerry runs
`hatbot review <host>:<owner/repo>#<number>`. The tool reviews the PR in two
independent Claude Code passes, each in its own herdr-core terminal, then
posts the result as the App.

## Goals

- One command reviews one PR, end to end.
- Works against three kinds of GitHub host, selected per run: github.com
  (personal), GitHub Enterprise Server (GHES), and GitHub Enterprise Cloud
  with Enterprise Managed Users (GHEC EMU). Each host has its own API base
  URL and its own GitHub App.
- Authenticates as a GitHub App (JWT, then an installation token). The
  installation token is used only by the Rust process and by git fetches. It
  is never given to Claude.
- Each PR is reviewed in its own detached git worktree at the PR's head SHA,
  so concurrent or repeated runs never touch each other or the user's
  checkouts.
- **Stage 1 (finder):** a Claude Code instance reads the PR and writes a
  markdown report of its findings. It cannot post anything.
- **Stage 2 (reviewer):** a separate, fresh Claude Code instance reads only
  the report and the PR's existing conversation state. It edits the report
  as needed, then decides the review: `COMMENT`, `REQUEST_CHANGES`, or
  `APPROVE`. It writes the review as JSON. It cannot reach GitHub.
- Stage 2 must not re-raise anything already discussed or resolved on the PR.
- Posts one pull request review as the App, with inline comments where
  lines map, and a summary body.
- Records every run, stage, and posted comment in a local SQLite database.

## Non-goals

- Webhooks, a server, or GitHub Actions triggers. Runs are manual only.
- Reacting to comments, pushes, or re-review requests.
- Merging, closing, labelling, or assigning PRs.
- Replying inside existing threads. (Revisit later if wanted.)
- Multi-repo batch runs.

## Anti-goals

- A review must never be posted with Kerry's personal token or through
  `gh auth` / the `kerryhatcher` login. If the App credential is missing,
  the tool fails. It does not fall back to a personal login.
- Private keys and installation tokens must never be printed, logged, written
  into the repo or a worktree's git config, stored in the database, or
  visible to either Claude instance.
- Stage 2 must never see stage 1's conversation. It gets the report file and
  the context file only.
- Unvalidated output from either stage must never be posted.
- A review must not be posted against a head SHA that is no longer the PR's
  current head. (A new push makes the review stale.)

## Constraints

- GitHub App: one per host. Each is created on that host with permissions
  Pull requests: read & write, Contents: read, Metadata: read, and installed
  on the target repos. A GitHub App cannot span hosts, so github.com, GHES,
  and each EMU enterprise need their own App and config profile.
- GHES and GHEC EMU may use an internal certificate authority. Each host can
  set a CA bundle path.
- App private key is a PEM file on Kerry's machine. Its path comes from
  config or an environment variable. It is never stored in the repo.
- Claude Code must already be logged in on the machine (or have an API key in
  its usual location). hatbot does not manage Claude credentials.
- herdr-core (`hc`) must be installed and on PATH (`~/.local/bin/hc`).
- Target platform: macOS first. Linux should work but is not tested.
- Git identity for this repo follows the personal-repo rule in
  `~/.claude/CLAUDE.md`.

## Approaches considered

1. **GitHub Actions workflow.** Not chosen: Kerry wants manual runs first.
2. **Webhook service.** Not chosen for v1: needs hosting and webhook
   verification.
3. **Local CLI on demand (chosen).** Smallest surface. Core logic is kept in
   a library so the other approaches can reuse it later.

## Design

### Components

- **Config** (`~/.config/hatbot/config.toml`, overridable by environment).
  One `[hosts.<name>]` table per GitHub host:
  - `api_base_url`: `https://api.github.com` for github.com; `https://<host>/api/v3`
    for GHES; for GHEC EMU, the enterprise's API URL (`https://api.github.com`,
    or the `ghe.com` tenant URL under data residency).
  - `web_base_url`: builds the review URL printed at the end.
  - `app_id` and `private_key_path`, specific to that host's App.
  - `ca_bundle` (optional): extra trusted CA certificates for that host.
  - `installation_id` (optional; otherwise looked up per repo via
    `GET /repos/{owner}/{repo}/installation`).
  - `allow_approve` (default `true`): whether stage 2 may choose `APPROVE`.
  - `keep_worktrees` (default `false`): keep worktrees after a successful
    post. Failed runs always keep theirs.
  - `default_host` (optional): used when the target omits the host.
  - `finder_model`, `reviewer_model` (optional; passed to Claude Code, so each
    stage can use a different model).
- **Repo cache:** `~/.cache/hatbot/repos/<host>/<owner>/<repo>.git`, a bare
  clone. Each run fetches `refs/pull/<N>/head` into it. The fetch uses the
  installation token through a one-off credential passed only to that git
  process, not stored in any config.
- **Auth:** sign a JWT (RS256, `iss` = app_id, `iat` = now − 60s, `exp` =
  now + 9 min). Exchange it at `POST /app/installations/{id}/access_tokens`
  for an installation token (about 1 hour). Keep it in memory only.
- **Storage** (SQLite, `~/.local/share/hatbot/hatbot.db`, via `rusqlite`):
  - `runs`: id, host, owner, repo, PR number, head SHA, started and finished
    times, status (`running`, `reviewed`, `posted`, `failed`, `stale`,
    `skipped_duplicate`), error text, run directory, `finder_model`,
    `reviewer_model`.
  - `stages`: run id, stage (`finder` or `reviewer`), terminal id from `hc`,
    started and finished times, status, report path, review path.
  - `posted_reviews`: run id, GitHub review id and URL, event type, number of
    inline comments.
  - `posted_comments`: host, owner, repo, PR, path, line, SHA-256 of the body,
    run id. Used to block re-posting the same comment across runs.
  - `hosts_seen`: host name, API base URL, App id, last-used time. Warns if a
    host's config changed since its last run.
  No tokens, keys, diffs, or report contents are stored.
- **Worktree:** `<run dir>/worktree`, created with
  `git worktree add --detach <run dir>/worktree <head SHA>` from the repo
  cache. Each run gets its own.

### Run layout

```
~/.cache/hatbot/runs/<run id>/
  context.json     PR metadata, file list, existing reviews and threads
  diff.patch       PR diff
  finder.prompt.md
  report.md        written by stage 1, edited by stage 2
  reviewer.prompt.md
  review.json      written by stage 2, validated before posting
  worktree/        detached checkout at the head SHA
```

### Command

```
hatbot review [<host>:]<owner/repo>#<number> --trust <untrusted|trusted> [--dry-run] [--force]
```

- Exactly one PR per invocation, named by its CLI value. No lists, globs, or
  "all open PRs" mode.
- `--trust` is required. Kerry sets it per PR. It is not inferred from the
  author, fork status, or association.
  - `untrusted` (my proposed default for stage 1 tools): Read, Grep, Glob
    only. No shell, no network.
  - `trusted`: adds Bash inside the worktree, so stages can run the project's
    tests and linters. Still no network, and no access outside the run
    directory and worktree.
- `--dry-run`: run both stages and print the review payload. Do not post.
- `--force`: post even if the App already reviewed this head SHA.

### Flow

1. Parse the target and load config. Refuse if the host has no profile.
2. Mint the App JWT and installation token.
3. Fetch PR metadata, the diff, the file list, and the conversation state:
   reviews, inline review threads with their resolved status (GraphQL
   `reviewThreads`), and issue comments.
   - If the App already reviewed this head SHA and `--force` is not set,
     print that review and stop (`skipped_duplicate`).
   - If the diff is over 3,000 lines or GitHub truncates the file list,
     fail (`failed`). Never review part of a PR.
4. Create the run directory, the repo-cache fetch, and the worktree. Write
   `context.json`, `diff.patch`, and both prompt files.
5. **Stage 1 (finder).** `hc run` a new Claude Code instance in
   `worktree/`. Its tools are read-only (Read, Grep, Glob). It writes
   `report.md`. The run waits for the terminal to finish. Missing or empty
   `report.md` fails the run.
6. **Stage 2 (reviewer).** `hc run` a second, fresh Claude Code instance. It
   reads `report.md` and `context.json`, and reads the worktree to verify
   claims. Its tools are read-only plus write access to `report.md` and
   `review.json` in the run directory. It may edit `report.md`, which is
   kept as a record. It writes `review.json`.
7. Validate `review.json`. Then check it against GitHub:
   - Current PR head SHA still equals the run's head SHA. Otherwise the run
     is `stale` and nothing is posted.
   - No inline comment targets a line that has any existing thread, resolved
     or open. Those items move to a `dropped` list in the database.
   - No inline comment's body hash appears in `posted_comments` for this PR.
8. Build the payload. Dry-run prints it and stops. Otherwise post it as the
   App (`POST /repos/{owner}/{repo}/pulls/{number}/reviews`, `commit_id` =
   head SHA). Record the result, then print the review URL.
9. Clean up the worktree unless it is kept by config or the run failed.

### Review output contract

Stage 2 writes `review.json`:

```json
{
  "event": "COMMENT | REQUEST_CHANGES | APPROVE",
  "summary": "string, required",
  "comments": [
    { "path": "src/x.rs", "line": 42, "side": "RIGHT", "body": "string" }
  ],
  "dropped": [
    { "finding": "string", "reason": "already discussed | resolved | not in diff | low confidence" }
  ]
}
```

- Validated with serde. Missing `event` or `summary`, an `event` the host
  does not allow (`APPROVE` with `allow_approve = false`), or a comment
  missing `path`, `line`, or `body` fails the run and nothing is posted.
- `REQUEST_CHANGES` must have at least one comment or a summary that names the
  blocking issue.
- A comment whose path/line is not in the diff is not dropped. Its text is
  appended to the summary under "Other notes".
- `dropped` is stored for audit and never posted.

### Error handling

- Missing key or App install on the repo: fail, naming the missing item. No
  fallback credential.
- Non-2xx from GitHub: print the status and GitHub's message, never the
  token.
- `hc` missing, a stage produces no output, or validation fails: mark the
  stage and run `failed`, keep the run directory, and print its path.
- Fetch failure in the repo cache: fail before any Claude instance starts.

## What's left to the builder

- Crate layout (binary plus library module), async runtime and HTTP client,
  JWT library, error types.
- Exact `hc run` invocation for a working directory and how to detect that a
  stage finished (verify against `hc --help` during build).
- How Claude Code's tool restrictions are set for each stage (permission
  settings file in the run directory).
- Prompt wording for both stages. Stage 2's prompt must say it may not repeat
  anything in the context's threads, resolved or open.
- Test strategy: unit tests for JWT claims, review validation, thread
  matching, and payload building. An end-to-end dry run against a fixture
  repository with stubbed Claude output.

## Answered by Kerry

- Hosts: github.com, GHES, and GHEC EMU, each as a config profile.
- SQLite for run tracking.
- Two-stage review: stage 1 writes a markdown report in its own worktree;
  stage 2 is a separate Claude instance that reviews the report, edits it,
  checks existing conversations, and posts the review (comments, request
  changes, or approve).
- One PR per run, passed as a CLI value. Kerry decides each PR's trust level.
  The tool does not decide it from the author or fork status.

## Open questions

None outstanding. The `--trust` levels in the command section are my proposal
for what trust controls; Kerry can change them when approving the doc.

## Calls I made (for review)

- Crate name `hatbot`, at the repo root, Rust edition 2024.
- Config at `~/.config/hatbot/config.toml`. Database at
  `~/.local/share/hatbot/hatbot.db`. Repo cache and runs under
  `~/.cache/hatbot/`.
- Target syntax `<host>:owner/repo#N`, bare form when `default_host` is set.
- The `--event` flag is removed. Stage 2 chooses the event. This replaces the
  earlier default of `COMMENT`.
- `APPROVE` is allowed by default, per Kerry's request. `allow_approve = false`
  turns it off per host.
- Stage 1 tools under `--trust untrusted`: Read, Grep, Glob only, with no shell
  or network. Under `--trust trusted`, Bash is added inside the worktree. Stage
  2 has the same tools plus write access to its two files only.
- The App token never enters a Claude instance. Only the Rust process posts.
- Large-PR limit of 3,000 diff lines.
- Duplicate check uses the App's bot user id, plus the `posted_comments`
  table, plus the existing thread list from GitHub. A PENDING review from a
  failed run is deleted before retrying.
